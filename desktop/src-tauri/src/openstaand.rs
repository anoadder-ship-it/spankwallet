// §207: duurzame blokkade. Vóór het versturen legt voer_uit (execute.rs) een
// record van de transactie vast in de app-datamap. Zolang dat record er is,
// weigert Rust een nieuwe uitvoering, ook na een herstart of crash. Het record
// verdwijnt alleen bij een vaststaande uitkomst, of als de gebruiker het
// bewust vrijgeeft.
//
// Al het lezen-en-dan-schrijven gebeurt met de Grendel in handen: een
// exclusieve bestandsvergrendeling, dus ook tussen twee processen van de app.
// Het besturingssysteem laat hem los als het proces stopt. Er is geen toestand
// in het geheugen: de map is de waarheid.
//
// Daarom ontstaan de map en het grendelbestand alleen bij het starten van de
// app (bij_start). Verdwijnt de map daarna, dan is ook een record weg, en mag een
// lege nieuwe map niet als "geen record" tellen. De map zelf kan leeg terugkomen
// (WebKit bewaart er ook gegevens); het grendelbestand niet.
//
// §209: bij een bevestigde betaling komt eerst de laatste betaling op schijf en
// verdwijnt daarna pas het record. Stopt de app ergens daartussen, dan staat er
// dus altijd minstens een van beide.
use crate::challenge::{read_action_nonce, SPANKWALLET_PROGRAM_ID};
use crate::execute::{lees_account_vanaf, vraag_status, ExecuteError, Statusronde};
use crate::rpc::{rpc_client, rpc_error_text};
use serde::{Deserialize, Serialize};
use solana_rpc_client::rpc_client::RpcClient;
use solana_sdk::{hash::hashv, pubkey::Pubkey, signature::Signature};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

const RECORDBESTAND: &str = "openstaande-transactie.json";
const TIJDELIJK_BESTAND: &str = "openstaande-transactie.json.tmp";
const GRENDELBESTAND: &str = "openstaande-transactie.lock";
const BETALINGBESTAND: &str = "laatste-betaling.json";
const TIJDELIJK_BETALINGBESTAND: &str = "laatste-betaling.json.tmp";
// Versie 1 (§207) had geen ontvanger en bedrag. Zo'n record kan er bij het
// bijwerken van de app nog staan en moet dan gewoon blijven blokkeren.
const RECORDVERSIE_ZONDER_BETALING: u32 = 1;
const RECORDVERSIE: u32 = 2;
const BETALINGVERSIE: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4096;
// Over te typen bij een onleesbaar record (dan is er geen handtekening).
const VRIJGAVETEKST: &str = "VRIJGEVEN";
const VRIJGAVETEKENS: usize = 8;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    versie: u32,
    handtekening: String,
    last_valid_block_height: u64,
    action_nonce: u64,
    wallet: String,
    // Samen aanwezig (versie 2) of samen afwezig (versie 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ontvanger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bedrag_lamports: Option<u64>,
    // Seconden sinds 1970, alleen om te tonen.
    tijdstip: u64,
    // Hash over de andere velden: een beschadigd getal is geldige JSON, en een
    // te lage lastValidBlockHeight zou vals bewijs geven.
    controle: String,
}

impl Record {
    pub(crate) fn nieuw(
        handtekening: &Signature,
        last_valid_block_height: u64,
        action_nonce: u64,
        wallet: &Pubkey,
        ontvanger: &Pubkey,
        bedrag_lamports: u64,
    ) -> Self {
        let mut record = Record {
            versie: RECORDVERSIE,
            handtekening: handtekening.to_string(),
            last_valid_block_height,
            action_nonce,
            wallet: wallet.to_string(),
            ontvanger: Some(ontvanger.to_string()),
            bedrag_lamports: Some(bedrag_lamports),
            tijdstip: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            controle: String::new(),
        };
        record.controle = record.bereken_controle();
        record
    }

    fn bereken_controle(&self) -> String {
        let Record {
            versie,
            handtekening,
            last_valid_block_height,
            action_nonce,
            wallet,
            ontvanger,
            bedrag_lamports,
            tijdstip,
            controle: _,
        } = self;
        let mut tekst = format!("{versie}|{handtekening}|{last_valid_block_height}|{action_nonce}|{wallet}|{tijdstip}");
        // Zonder deze velden is de tekst precies die van versie 1.
        if let (Some(ontvanger), Some(bedrag)) = (ontvanger, bedrag_lamports) {
            tekst.push_str(&format!("|{ontvanger}|{bedrag}"));
        }
        hashv(&[tekst.as_bytes()]).to_string()
    }

    fn ontleed(bytes: &[u8]) -> Result<Self, String> {
        let record: Record = serde_json::from_slice(bytes).map_err(|e| format!("geen geldig record: {e}"))?;
        match (record.versie, &record.ontvanger, record.bedrag_lamports) {
            (RECORDVERSIE_ZONDER_BETALING, None, None) | (RECORDVERSIE, Some(_), Some(_)) => {}
            (RECORDVERSIE_ZONDER_BETALING | RECORDVERSIE, ..) => {
                return Err("ontvanger en bedrag passen niet bij de versie".to_string());
            }
            (versie, ..) => return Err(format!("onbekende versie {versie}")),
        }
        if record.controle != record.bereken_controle() {
            return Err("controlegetal klopt niet".to_string());
        }
        record.sleutels()?;
        Ok(record)
    }

    fn sleutels(&self) -> Result<(Signature, Pubkey), String> {
        let handtekening = Signature::from_str(&self.handtekening).map_err(|_| "handtekening niet te lezen".to_string())?;
        let wallet = Pubkey::from_str(&self.wallet).map_err(|_| "wallet niet te lezen".to_string())?;
        if let Some(ontvanger) = &self.ontvanger {
            Pubkey::from_str(ontvanger).map_err(|_| "ontvanger niet te lezen".to_string())?;
        }
        Ok((handtekening, wallet))
    }
}

// §209: de laatste bevestigde betaling, alleen om te tonen; blokkeert nooit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Betaling {
    versie: u32,
    handtekening: String,
    wallet: String,
    // Leeg (null) als het record nog van versie 1 was.
    ontvanger: Option<String>,
    bedrag_lamports: Option<u64>,
    // Het tijdstip van versturen, uit het record.
    tijdstip: u64,
    controle: String,
}

impl Betaling {
    fn uit(record: &Record) -> Self {
        let mut betaling = Betaling {
            versie: BETALINGVERSIE,
            handtekening: record.handtekening.clone(),
            wallet: record.wallet.clone(),
            ontvanger: record.ontvanger.clone(),
            bedrag_lamports: record.bedrag_lamports,
            tijdstip: record.tijdstip,
            controle: String::new(),
        };
        betaling.controle = betaling.bereken_controle();
        betaling
    }

    fn bereken_controle(&self) -> String {
        let Betaling { versie, handtekening, wallet, ontvanger, bedrag_lamports, tijdstip, controle: _ } = self;
        hashv(&[format!("{versie}|{handtekening}|{wallet}|{ontvanger:?}|{bedrag_lamports:?}|{tijdstip}").as_bytes()]).to_string()
    }

    fn ontleed(bytes: &[u8]) -> Result<Self, String> {
        let betaling: Betaling = serde_json::from_slice(bytes).map_err(|e| format!("geen geldige betaling: {e}"))?;
        if betaling.versie != BETALINGVERSIE {
            return Err(format!("onbekende versie {}", betaling.versie));
        }
        if betaling.controle != betaling.bereken_controle() {
            return Err("controlegetal klopt niet".to_string());
        }
        Ok(betaling)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Stand {
    Geen,
    Openstaand(Record),
    // Beschadigd, onbekend of niet te openen: blokkeert net zo hard.
    Onleesbaar(String),
}

// None: het bestand bestaat niet. Elke andere fout is een reden met het pad.
fn lees_bestand<T>(pad: &Path, ontleed: impl FnOnce(&[u8]) -> Result<T, String>) -> Result<Option<T>, String> {
    let inhoud = match fs::symlink_metadata(pad) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(info) if !info.is_file() => Err("geen gewoon bestand".to_string()),
        Ok(info) if info.len() > MAX_RECORD_BYTES => Err("te groot".to_string()),
        Ok(_) => fs::read(pad).map_err(|e| e.to_string()),
    };
    inhoud.and_then(|bytes| ontleed(&bytes)).map(Some).map_err(|reden| format!("{}: {reden}", pad.display()))
}

// Alleen "bestaat niet" telt als geen record; elke andere fout blokkeert.
pub(crate) fn lees(map: &Path) -> Stand {
    match lees_bestand(&map.join(RECORDBESTAND), Record::ontleed) {
        Ok(None) => Stand::Geen,
        Ok(Some(record)) => Stand::Openstaand(record),
        Err(reden) => Stand::Onleesbaar(reden),
    }
}

fn opslagfout(wat: &str, fout: &io::Error) -> ExecuteError {
    ExecuteError::OpslagFout(format!("{wat}: {fout}"))
}

fn onleesbaar(reden: &str) -> ExecuteError {
    ExecuteError::Geblokkeerd(format!(
        "Er staat een openstaande transactie vast, maar het record is niet te lezen. Er is nu niets verstuurd. {reden}"
    ))
}

fn alleen_eigenaar(opties: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(opties, 0o600);
    opties
}

fn synchroniseer_map(map: &Path) -> io::Result<()> {
    // Windows kan een map niet zo openen; daar is dit niet afgedekt.
    #[cfg(unix)]
    File::open(map)?.sync_all()?;
    let _ = map;
    Ok(())
}

// Maakt de map en het grendelbestand aan als ze er niet zijn; een bestaand
// record blijft staan. create_new opent nooit iets wat er al staat, dus dit
// blijft niet hangen op een named pipe en volgt geen symlink.
fn maak_datamap(map: &Path) -> Result<(), ExecuteError> {
    fs::create_dir_all(map).map_err(|e| opslagfout(&format!("app-datamap {} niet te maken", map.display()), &e))?;
    let pad = map.join(GRENDELBESTAND);
    match alleen_eigenaar(OpenOptions::new().write(true).create_new(true)).open(&pad) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            Err(opslagfout(&format!("grendelbestand {} niet te maken", pad.display()), &e))
        }
        _ => Ok(()),
    }
}

// Alleen aanroepen bij het starten van de app. Een fout houdt de app niet
// tegen: zonder grendelbestand weigert Grendel::neem met een melding.
pub(crate) fn bij_start(app: &AppHandle) {
    if let Err(e) = gegevensmap(app).and_then(|map| maak_datamap(&map)) {
        eprintln!("{e:?}");
    }
}

// Eerst kijken, dan pas openen: openen van een named pipe blijft hangen.
fn grendelpad(map: &Path) -> Result<PathBuf, ExecuteError> {
    let pad = map.join(GRENDELBESTAND);
    match fs::symlink_metadata(&pad) {
        Ok(info) if info.is_file() => Ok(pad),
        Ok(_) => Err(ExecuteError::OpslagFout(format!("{} is geen gewoon bestand. Er is nu niets verstuurd.", pad.display()))),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(ExecuteError::OpslagFout(format!(
            "De app-datamap of het grendelbestand daarin ontbreekt: {}. Er is nu niets verstuurd. Zet de map terug. \
             Start je de app opnieuw zonder die map, dan weet de app niet meer of er nog een transactie openstond; \
             kijk dan eerst in een explorer.",
            pad.display()
        ))),
        Err(e) => Err(opslagfout(&format!("grendelbestand {} niet te controleren", pad.display()), &e)),
    }
}

pub(crate) struct Grendel {
    map: PathBuf,
    // Vergrendeld zolang deze waarde leeft.
    bestand: File,
}

// Alleen sluiten is niet genoeg: start een andere draad net een kindproces,
// dan houdt de kopie van de handle daarin de vergrendeling nog even vast.
// Uitdrukkelijk ontgrendelen geldt voor alle kopieën.
impl Drop for Grendel {
    fn drop(&mut self) {
        let _ = self.bestand.unlock();
    }
}

impl Grendel {
    pub(crate) fn neem(map: &Path) -> Result<Self, ExecuteError> {
        let pad = grendelpad(map)?;
        // Zonder create: verdwijnt hij net nu, dan is dat een fout.
        let bestand = OpenOptions::new()
            .write(true)
            .open(&pad)
            .map_err(|e| opslagfout(&format!("grendelbestand {} niet te openen", pad.display()), &e))?;
        match bestand.try_lock() {
            Ok(()) => Ok(Grendel { map: map.to_path_buf(), bestand }),
            Err(TryLockError::WouldBlock) => Err(ExecuteError::Geblokkeerd(
                "Er loopt al een uitvoering of statuscontrole. Wacht op het resultaat; er is nu niets verstuurd.".to_string(),
            )),
            Err(TryLockError::Error(e)) => Err(opslagfout("grendelbestand niet te vergrendelen", &e)),
        }
    }

    pub(crate) fn lees(&self) -> Stand {
        lees(&self.map)
    }

    pub(crate) fn weiger_bij_record(&self) -> Result<(), ExecuteError> {
        match self.lees() {
            Stand::Geen => Ok(()),
            Stand::Onleesbaar(reden) => Err(onleesbaar(&reden)),
            Stand::Openstaand(record) => Err(ExecuteError::Geblokkeerd(format!(
                "Er staat nog een transactie open die mogelijk al uitgevoerd is. Er is nu niets verstuurd. \
                 Controleer eerst de status van:\n{}",
                record.handtekening
            ))),
        }
    }

    // Pas na Ok mag er verstuurd worden. Bij een fout is er niets verstuurd, en
    // wordt een al hernoemd record weer weggehaald; lukt dat niet, dan
    // blokkeert het, en geeft de statuscontrole later uitsluitsel.
    pub(crate) fn schrijf(&self, record: &Record) -> Result<(), ExecuteError> {
        self.weiger_bij_record()?;
        self.schrijf_bestand(TIJDELIJK_BESTAND, RECORDBESTAND, record).map_err(|e| {
            let _ = fs::remove_file(self.map.join(TIJDELIJK_BESTAND));
            let _ = self.wis();
            opslagfout("Niet verstuurd: de transactie kon niet eerst op schijf worden vastgelegd", &e)
        })
    }

    // Bevestigd: eerst de laatste betaling duurzaam op schijf, dan pas het
    // record weg. Bij een fout blijft het record staan en blokkeert het. Die
    // fout is geen mislukte betaling; de aanroeper mag dat ook niet melden.
    pub(crate) fn rond_betaling_af(&self, record: &Record) -> Result<(), String> {
        stoppunt("bevestigd");
        self.schrijf_bestand(TIJDELIJK_BETALINGBESTAND, BETALINGBESTAND, &Betaling::uit(record)).map_err(|e| {
            let _ = fs::remove_file(self.map.join(TIJDELIJK_BETALINGBESTAND));
            format!("De laatste betaling is niet op schijf te zetten: {e}")
        })?;
        stoppunt("bewaard");
        self.wis().map_err(|e| format!("Het record is niet te wissen: {e}"))?;
        stoppunt("gewist");
        Ok(())
    }

    fn schrijf_bestand(&self, tijdelijk: &str, definitief: &str, inhoud: &impl Serialize) -> io::Result<()> {
        let tijdelijk = self.map.join(tijdelijk);
        // Restant van een crash vóór het hernoemen: dat telt nergens als record.
        match fs::remove_file(&tijdelijk) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut bestand = alleen_eigenaar(OpenOptions::new().write(true).create_new(true)).open(&tijdelijk)?;
        bestand.write_all(&serde_json::to_vec(inhoud)?)?;
        bestand.sync_all()?;
        drop(bestand);
        stoppunt(definitief);
        fs::rename(&tijdelijk, self.map.join(definitief))?;
        synchroniseer_map(&self.map)
    }

    // Komt het record na een crash terug doordat de map nog niet op schijf
    // stond, dan blokkeert het onnodig; dat is de veilige kant.
    pub(crate) fn wis(&self) -> io::Result<()> {
        match fs::remove_file(self.map.join(RECORDBESTAND)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let _ = synchroniseer_map(&self.map);
        Ok(())
    }
}

// Alleen in de tests: stopt het proces hier meteen, zoals bij een crash. In de
// app zelf doet dit niets.
#[cfg(not(test))]
pub(crate) fn stoppunt(_plek: &str) {}
#[cfg(test)]
pub(crate) use tests::stoppunt;

pub(crate) fn gegevensmap(app: &AppHandle) -> Result<PathBuf, ExecuteError> {
    // Zelfde map als het fee-payer-snapshot (fee_payer.rs).
    app.path().app_local_data_dir().map_err(|e| ExecuteError::OpslagFout(format!("app-datamap onbekend: {e}")))
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "soort", rename_all = "camelCase")]
pub enum OpenstaandInfo {
    Geen,
    Openstaand { handtekening: String, wallet: String, tijdstip: u64 },
    Onleesbaar { reden: String },
}

fn info(map: &Path) -> Result<OpenstaandInfo, ExecuteError> {
    Ok(match lees(map) {
        // Zonder datamap is "geen record" niets waard.
        Stand::Geen => grendelpad(map).map(|_| OpenstaandInfo::Geen)?,
        Stand::Openstaand(r) => OpenstaandInfo::Openstaand { handtekening: r.handtekening, wallet: r.wallet, tijdstip: r.tijdstip },
        Stand::Onleesbaar(reden) => OpenstaandInfo::Onleesbaar { reden },
    })
}

#[tauri::command]
pub fn openstaande_transactie(app: AppHandle) -> Result<OpenstaandInfo, ExecuteError> {
    info(&gegevensmap(&app)?)
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "soort", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LaatsteBetalingInfo {
    Geen,
    Betaling {
        handtekening: String,
        wallet: String,
        ontvanger: Option<String>,
        // Als tekst: JavaScript rondt grote getallen af.
        bedrag_lamports: Option<String>,
        tijdstip: u64,
    },
    Onleesbaar {
        reden: String,
    },
}

fn laatste_info(map: &Path) -> Result<LaatsteBetalingInfo, ExecuteError> {
    Ok(match lees_bestand(&map.join(BETALINGBESTAND), Betaling::ontleed) {
        // Zonder datamap is "geen betaling" niets waard.
        Ok(None) => grendelpad(map).map(|_| LaatsteBetalingInfo::Geen)?,
        Ok(Some(b)) => LaatsteBetalingInfo::Betaling {
            handtekening: b.handtekening,
            wallet: b.wallet,
            ontvanger: b.ontvanger,
            bedrag_lamports: b.bedrag_lamports.map(|bedrag| bedrag.to_string()),
            tijdstip: b.tijdstip,
        },
        Err(reden) => LaatsteBetalingInfo::Onleesbaar { reden },
    })
}

#[tauri::command]
pub fn laatste_betaling(app: AppHandle) -> Result<LaatsteBetalingInfo, ExecuteError> {
    laatste_info(&gegevensmap(&app)?)
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Uitkomst {
    Geen,
    Bevestigd,
    Mislukt,
    NietUitgevoerd,
    // Het record blijft staan.
    Onbekend,
}

#[derive(Serialize, Debug)]
pub struct Controleuitslag {
    pub uitkomst: Uitkomst,
    #[serde(serialize_with = "crate::rpc::serialize_redacted")]
    pub melding: String,
}

#[tauri::command]
pub fn controleer_openstaande_transactie(app: AppHandle) -> Result<Controleuitslag, ExecuteError> {
    controleer(&gegevensmap(&app)?, rpc_client)
}

fn controleer(map: &Path, maak_rpc: impl FnOnce() -> Result<RpcClient, String>) -> Result<Controleuitslag, ExecuteError> {
    let grendel = Grendel::neem(map)?;
    let record = match grendel.lees() {
        Stand::Geen => {
            return Ok(Controleuitslag { uitkomst: Uitkomst::Geen, melding: "Er staat geen transactie open.".to_string() })
        }
        Stand::Openstaand(record) => record,
        Stand::Onleesbaar(reden) => return Err(onleesbaar(&reden)),
    };
    let rpc = maak_rpc().map_err(ExecuteError::RpcError)?;
    let (uitkomst, mut tekst) = bepaal_uitkomst(&rpc, &record);
    match uitkomst {
        Uitkomst::Bevestigd => {
            // Een opslagfout maakt van een geslaagde betaling geen fout.
            if let Err(reden) = grendel.rond_betaling_af(&record) {
                tekst.push_str(&format!(" Alleen het bijwerken op schijf lukte niet; Execute blijft uit. {reden}."));
            }
        }
        Uitkomst::Onbekend => {}
        _ => grendel.wis().map_err(|e| opslagfout(&format!("{tekst} Het record is niet te wissen"), &e))?,
    }
    Ok(Controleuitslag { uitkomst, melding: format!("{tekst} Handtekening:\n{}", record.handtekening) })
}

// Bewijs dat de transactie niet is uitgevoerd en dat ook niet meer kan.
// Elk verzoek kan bij een andere node uitkomen, en die kan achterlopen. Daarom
// deze volgorde (gelezen in Agave 4.1.2, rpc/src/rpc.rs en runtime/src/bank.rs):
//
// 1. getEpochInfo op finalized: slot S en blokhoogte H van dezelfde bank
//    (getBlockHeight geeft geen slot). Een achterlopende node meldt een te
//    lage H, nooit een te hoge. De transactie kan landen tot en met hoogte
//    lastValidBlockHeight + 1; is H groter dan lastValidBlockHeight, dan zit
//    elk blok waarin ze kon landen in de finalized keten tot en met S.
// 2. getSignatureStatuses, pas daarna: "geen status" van vóór stap 1 kan
//    intussen verouderd zijn. Het antwoord moet van een node op slot S of later
//    komen. Dit is nog geen bewijs: een node zonder volledige geschiedenis (of
//    met een storing in de opslag daarvan) antwoordt ook null.
// 3. De wallet op finalized met minContextSlot S, en het slot in het antwoord
//    zelf nagekeken. Een geslaagde execute verhoogt action_nonce in dezelfde
//    transactie, de nonce gaat nooit omlaag en een wallet kan niet gesloten
//    worden. Staat op S of later nog de nonce van het record, dan is de
//    betaling niet uitgevoerd.
//
// Hoogte of nonce eerst lezen en pas later de rest zou vals bewijs kunnen
// geven: een oude nonce lijkt altijd "onveranderd". Een node die bewust liegt,
// valt hier buiten; dat vertrouwen in de RPC-aanbieder had de app al.
fn bepaal_uitkomst(rpc: &RpcClient, record: &Record) -> (Uitkomst, String) {
    let blijft = |reden: String| (Uitkomst::Onbekend, format!("Nog geen uitsluitsel: {reden}. Execute blijft uit."));
    let (handtekening, wallet) = match record.sleutels() {
        Ok(sleutels) => sleutels,
        Err(reden) => return blijft(reden),
    };
    if !rpc.commitment().is_finalized() {
        return blijft("de RPC-client staat niet op finalized".to_string());
    }

    let hoogte = rpc.get_epoch_info();
    let status_slot = match vraag_status(rpc, &handtekening, true) {
        Statusronde::Klaar(Ok(())) => return (Uitkomst::Bevestigd, "De transactie is uitgevoerd en definitief bevestigd.".to_string()),
        Statusronde::Klaar(Err(fout)) => {
            return (Uitkomst::Mislukt, format!("De transactie is op de keten mislukt ({fout}); er is niets overgemaakt."))
        }
        Statusronde::NogNiet(reden) | Statusronde::Fout(reden) => return blijft(reden),
        Statusronde::GeenStatus { slot } => slot,
    };
    let hoogte = match hoogte {
        Ok(hoogte) => hoogte,
        Err(e) => return blijft(format!("geen status, en de blokhoogte is niet op te vragen: {}", rpc_error_text(&e))),
    };
    if hoogte.block_height <= record.last_valid_block_height {
        return blijft(format!(
            "geen status, maar de transactie kan nog landen (blokhoogte {}, geldig tot en met {})",
            hoogte.block_height, record.last_valid_block_height
        ));
    }
    let vanaf = hoogte.absolute_slot;
    if status_slot < vanaf {
        return blijft(format!("de node die de status gaf loopt achter (slot {status_slot}, nodig {vanaf})"));
    }
    let (account, account_slot) = match lees_account_vanaf(rpc, &wallet, Some(vanaf)) {
        Ok(antwoord) => antwoord,
        Err(e) => return blijft(format!("geen status, en de wallet is niet te lezen: {e:?}")),
    };
    if account_slot < vanaf {
        return blijft(format!("de node die de wallet gaf loopt achter (slot {account_slot}, nodig {vanaf})"));
    }
    if account.owner != SPANKWALLET_PROGRAM_ID {
        return blijft("het wallet-account is niet van het Spankwallet-programma".to_string());
    }
    match read_action_nonce(&account.data) {
        Ok(nonce) if nonce == record.action_nonce => (
            Uitkomst::NietUitgevoerd,
            "Niet uitgevoerd: de transactie is verlopen en de wallet is er niet door veranderd.".to_string(),
        ),
        Ok(nonce) => blijft(format!(
            "geen status, maar de action_nonce van de wallet is veranderd ({} werd {nonce}): \
             mogelijk is de transactie toch uitgevoerd. Kijk in een explorer",
            record.action_nonce
        )),
        Err(reden) => blijft(reden),
    }
}

#[tauri::command]
pub fn geef_openstaande_transactie_vrij(app: AppHandle, bevestiging: String) -> Result<(), ExecuteError> {
    geef_vrij(&gegevensmap(&app)?, &bevestiging)
}

fn geef_vrij(map: &Path, bevestiging: &str) -> Result<(), ExecuteError> {
    let grendel = Grendel::neem(map)?;
    let (verwacht, wat) = match grendel.lees() {
        Stand::Geen => return Ok(()),
        Stand::Openstaand(record) => {
            (record.handtekening.chars().take(VRIJGAVETEKENS).collect(), "de eerste 8 tekens van de handtekening")
        }
        Stand::Onleesbaar(_) => (VRIJGAVETEKST.to_string(), "het woord VRIJGEVEN"),
    };
    if bevestiging != verwacht {
        return Err(ExecuteError::Geblokkeerd(format!("Niet vrijgegeven: typ precies {wat} over.")));
    }
    grendel.wis().map_err(|e| opslagfout("Niet vrijgegeven: het record is niet te wissen", &e))
}

// Nepdata, een tijdelijke map per test en een nepnode op 127.0.0.1 achter het
// echte transport. voer_uit is het hele pad van execute_action, op Tauri en
// Stronghold na.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::challenge::{action_nonce_le_bytes, build_expected_challenge};
    use crate::execute::{voer_uit, Betaler, Bevestigtijden, ExecuteActionInput};
    use crate::fee_payer::FeePayerError;
    use crate::rpc_sender::{client_voor_url, loopback};
    use base64::{engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}, Engine};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const WALLET: Pubkey = Pubkey::new_from_array([0x11; 32]);
    const ONTVANGER: Pubkey = Pubkey::new_from_array([0x22; 32]);
    const BETALER: Pubkey = Pubkey::new_from_array([0x33; 32]);
    const EIGEN: [u8; 64] = [0x55; 64];
    const EERDER: [u8; 64] = [0x66; 64];
    const NONCE: u64 = 7;
    const BEDRAG: u64 = 1_000_000;
    const STOPCODE: i32 = 86;
    const GELDIG_TOT: u64 = 1150;
    const TIJDEN: Bevestigtijden = Bevestigtijden { interval: Duration::from_millis(5), tijdsgrens: Duration::from_millis(60) };

    fn eigen() -> String {
        Signature::from(EIGEN).to_string()
    }

    fn result(waarde: Value) -> String {
        loopback::ok(&json!({ "jsonrpc": "2.0", "id": loopback::ID, "result": waarde }).to_string())
    }

    fn fout(code: i64) -> String {
        loopback::ok(&json!({ "jsonrpc": "2.0", "id": loopback::ID, "error": { "code": code, "message": "nep" } }).to_string())
    }

    fn met_slot(slot: u64, waarde: Value) -> String {
        result(json!({ "context": { "slot": slot }, "value": waarde }))
    }

    fn status(niveau: &str, fout: Option<Value>) -> Value {
        json!([{
            "slot": 900,
            "confirmations": if niveau == "finalized" { Value::Null } else { json!(3) },
            "status": fout.clone().map_or(json!({ "Ok": null }), |f| json!({ "Err": f })),
            "err": fout,
            "confirmationStatus": niveau,
        }])
    }

    fn instructiefout() -> Option<Value> {
        Some(json!({ "InstructionError": [1, { "Custom": 6001 }] }))
    }

    // Alles wat aan het versturen voorafgaat, en versturen zelf.
    fn verzenden(methode: &str) -> String {
        match methode {
            "getBalance" => met_slot(1, json!(1_000_000)),
            "getLatestBlockhash" => {
                let hash = Pubkey::new_from_array([0x44; 32]).to_string();
                met_slot(1, json!({ "blockhash": hash, "lastValidBlockHeight": GELDIG_TOT }))
            }
            "sendTransaction" => result(json!(eigen())),
            _ => fout(-32601),
        }
    }

    fn node(antwoord: impl Fn(&str) -> String + Send + Sync + 'static) -> loopback::Server {
        loopback::start(move |methode, _, s| s.antwoord(&antwoord(methode)))
    }

    // Een node waarop de status altijd `lijst` is.
    fn node_met_status(lijst: Value) -> loopback::Server {
        node(move |m| if m == "getSignatureStatuses" { met_slot(1, lijst.clone()) } else { verzenden(m) })
    }

    fn invoer() -> ExecuteActionInput {
        let bedrag = BEDRAG;
        let payload = [&action_nonce_le_bytes(NONCE)[..], ONTVANGER.as_ref(), &bedrag.to_le_bytes()].concat();
        let challenge = URL_SAFE_NO_PAD.encode(build_expected_challenge(&WALLET, b"execute", &payload));
        let handtekening = p256::ecdsa::Signature::from_scalars([1u8; 32], [1u8; 32]).unwrap();
        ExecuteActionInput {
            wallet_pda: WALLET.to_string(),
            recipient: ONTVANGER.to_string(),
            amount_lamports: bedrag,
            action_nonce: NONCE,
            client_data_json_b64url: URL_SAFE_NO_PAD.encode(json!({ "challenge": challenge }).to_string()),
            authenticator_data_b64url: URL_SAFE_NO_PAD.encode([0u8; 37]),
            signature_der_b64url: URL_SAFE_NO_PAD.encode(handtekening.to_der().as_bytes()),
            passkey_compressed_pubkey_b64url: URL_SAFE_NO_PAD.encode([2u8; 33]),
        }
    }

    fn voer(map: &Path, server: &loopback::Server) -> Result<String, ExecuteError> {
        let betaler = Betaler {
            adres: &|| Ok::<_, FeePayerError>(BETALER.to_string()),
            onderteken: &|_| Ok(EIGEN),
        };
        voer_uit(map, invoer(), || client_voor_url(server.url.clone()), betaler, TIJDEN).map(|r| r.signature)
    }

    fn keer(server: &loopback::Server, methode: &str) -> usize {
        server.verzoeken().iter().filter(|m| *m == methode).count()
    }

    fn geblokkeerd<T: std::fmt::Debug>(r: Result<T, ExecuteError>) -> String {
        match r {
            Err(ExecuteError::Geblokkeerd(tekst)) => tekst,
            andere => panic!("verwacht Geblokkeerd, kreeg {andere:?}"),
        }
    }

    fn nep_record() -> Record {
        Record::nieuw(&Signature::from(EIGEN), GELDIG_TOT, NONCE, &WALLET, &ONTVANGER, BEDRAG)
    }

    // Zoals c2e06ed het schreef (§207). Het controlegetal is buiten deze code
    // om berekend: base58(sha256("1|handtekening|1150|7|wallet|1766400000")).
    const RECORD_VERSIE_1: &str = r#"{"versie":1,"handtekening":"2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU","lastValidBlockHeight":1150,"actionNonce":7,"wallet":"29d2S7vB453rNYFdR5Ycwt7y9haRT5fwVwL9zTmBhfV2","tijdstip":1766400000,"controle":"HFw8o65DrR86tN7PudEizap5WXCsrhnFoU4LDmDAgqti"}"#;

    // Een eerdere betaling, om te zien of die blijft staan of vervangen wordt.
    fn zet_eerdere_betaling(map: &Path) {
        let eerder = Betaling::uit(&Record::nieuw(&Signature::from(EERDER), 1, 1, &WALLET, &ONTVANGER, 5));
        fs::write(map.join(BETALINGBESTAND), serde_json::to_vec(&eerder).unwrap()).unwrap();
    }

    // De handtekening van de getoonde laatste betaling.
    fn laatste(map: &Path) -> String {
        match laatste_info(map) {
            Ok(LaatsteBetalingInfo::Betaling { handtekening, .. }) => handtekening,
            andere => panic!("verwacht een betaling, kreeg {andere:?}"),
        }
    }

    fn eerder() -> String {
        Signature::from(EERDER).to_string()
    }

    pub(crate) fn stoppunt(plek: &str) {
        if std::env::var("OPENSTAAND_STOPPUNT").is_ok_and(|p| p == plek) {
            std::process::exit(STOPCODE);
        }
    }

    // Een datamap zoals die er na het starten van de app is.
    fn verse_map() -> tempfile::TempDir {
        let map = tempfile::tempdir().unwrap();
        maak_datamap(map.path()).unwrap();
        map
    }

    fn opslagfout_met<T: std::fmt::Debug>(r: Result<T, ExecuteError>, pad: &Path) {
        match r {
            Err(ExecuteError::OpslagFout(tekst)) => assert!(tekst.contains(&pad.display().to_string()), "{tekst}"),
            andere => panic!("verwacht OpslagFout, kreeg {andere:?}"),
        }
    }

    fn map_met_record() -> tempfile::TempDir {
        let map = verse_map();
        Grendel::neem(map.path()).unwrap().schrijf(&nep_record()).unwrap();
        map
    }

    fn record_op_schijf(map: &Path) -> Record {
        match lees(map) {
            Stand::Openstaand(r) => r,
            andere => panic!("verwacht een record, kreeg {andere:?}"),
        }
    }

    // B1. Op het moment dat sendTransaction aankomt, staat het volledige record
    // er al, met rechten 600, en is er geen tijdelijk bestand meer.
    #[test]
    fn openstaand_record_staat_op_schijf_voor_het_versturen() {
        let map = verse_map();
        let gezien = Arc::new(Mutex::new(None));
        let (pad, waarneming) = (map.path().to_path_buf(), gezien.clone());
        let server = node(move |m| {
            if m == "sendTransaction" {
                *waarneming.lock().unwrap() = Some((lees(&pad), pad.join(TIJDELIJK_BESTAND).exists()));
            }
            if m == "getSignatureStatuses" { met_slot(1, status("finalized", None)) } else { verzenden(m) }
        });
        assert_eq!(voer(map.path(), &server).unwrap(), eigen());
        let Some((Stand::Openstaand(r), false)) = gezien.lock().unwrap().take() else { panic!("geen record bij het versturen") };
        assert_eq!((r.handtekening.as_str(), r.last_valid_block_height, r.action_nonce), (eigen().as_str(), GELDIG_TOT, NONCE));
        assert_eq!(r.wallet, WALLET.to_string());
        assert_eq!((r.versie, r.ontvanger, r.bedrag_lamports), (2, Some(ONTVANGER.to_string()), Some(BEDRAG)));
        let nu = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!((nu - 60..=nu).contains(&r.tijdstip), "{}", r.tijdstip);
        assert_eq!(keer(&server, "sendTransaction"), 1);
        assert_eq!(keer(&server, "getLatestBlockhash"), 1);
    }

    #[cfg(unix)]
    #[test]
    fn openstaand_bestanden_hebben_rechten_600() {
        use std::os::unix::fs::PermissionsExt;
        let map = map_met_record();
        let ander = verse_map();
        voer(ander.path(), &node_met_status(status("finalized", None))).unwrap();
        fs::rename(ander.path().join(BETALINGBESTAND), map.path().join(BETALINGBESTAND)).unwrap();
        for naam in [RECORDBESTAND, GRENDELBESTAND, BETALINGBESTAND] {
            let rechten = fs::metadata(map.path().join(naam)).unwrap().permissions().mode() & 0o777;
            assert_eq!(rechten, 0o600, "{naam}: {rechten:o}");
        }
    }

    // De volgorde die een test zonder stroomuitval niet kan zien: bestand naar
    // schijf, dan hernoemen, dan de map naar schijf.
    #[test]
    fn openstaand_brontest_fsync_volgorde() {
        let bron = include_str!("openstaand.rs");
        let functie = &bron[bron.find("    fn schrijf_bestand(").unwrap()..];
        let functie = &functie[..functie.find("\n    }\n").unwrap()];
        let plaats = |s: &str| functie.find(s).unwrap_or_else(|| panic!("{s} ontbreekt"));
        let volgorde = ["create_new(true)", "write_all(", "bestand.sync_all()?", "fs::rename(", "synchroniseer_map(&self.map)"].map(plaats);
        assert!(volgorde.is_sorted(), "{volgorde:?}");
        assert!(bron.contains("File::open(map)?.sync_all()?;"));
    }

    // B1. Schrijven lukt niet: niets verstuurd, eigen foutsoort.
    #[test]
    fn openstaand_schrijffout_verstuurt_niets() {
        // De plek van het tijdelijke bestand is bezet door een volle map.
        let map = verse_map();
        fs::create_dir_all(map.path().join(TIJDELIJK_BESTAND).join("bezet")).unwrap();
        let server = node_met_status(status("finalized", None));
        match voer(map.path(), &server) {
            Err(ExecuteError::OpslagFout(tekst)) => assert!(tekst.contains("Niet verstuurd"), "{tekst}"),
            andere => panic!("verwacht OpslagFout, kreeg {andere:?}"),
        }
        assert_eq!(server.verzoeken(), ["getBalance", "getLatestBlockhash"]);
        assert_eq!(lees(map.path()), Stand::Geen);
        // De datamap zelf is niet te maken: geen enkel verzoek.
        let bestand = map.path().join("bestand");
        fs::write(&bestand, "x").unwrap();
        let server = node_met_status(status("finalized", None));
        assert!(matches!(voer(&bestand, &server), Err(ExecuteError::OpslagFout(_))));
        assert!(server.verzoeken().is_empty());
    }

    // De map mag wel beschreven, maar niet gelezen worden: hernoemen lukt, de
    // fsync van de map niet. Niets verstuurd, en het record is teruggedraaid.
    #[cfg(unix)]
    #[test]
    fn openstaand_fsync_fout_van_de_map_verstuurt_niets() {
        let map = verse_map();
        let server = node_met_status(status("finalized", None));
        rechten(map.path(), 0o300);
        let als_root = File::open(map.path()).is_ok();
        let uitslag = voer(map.path(), &server);
        rechten(map.path(), 0o700);
        if als_root {
            return; // root mag altijd lezen; dan valt er niets te testen
        }
        assert!(matches!(uitslag, Err(ExecuteError::OpslagFout(_))), "{uitslag:?}");
        assert_eq!(keer(&server, "sendTransaction"), 0);
        assert_eq!(lees(map.path()), Stand::Geen);
    }

    // Wissen lukt niet na een bevestigde betaling: dat blijft een succes, geen
    // fout waarop iemand opnieuw goedkeurt, en het record blijft blokkeren.
    #[cfg(unix)]
    #[test]
    fn openstaand_wissen_mislukt_na_succes_blijft_succes_en_blokkeert() {
        let map = verse_map();
        let pad = map.path().to_path_buf();
        let server = node(move |m| match m {
            "getSignatureStatuses" => {
                rechten(&pad, 0o500);
                met_slot(1, status("finalized", None))
            }
            _ => verzenden(m),
        });
        let uitslag = voer(map.path(), &server);
        let als_root = fs::write(map.path().join("proef"), "").is_ok();
        rechten(map.path(), 0o700);
        assert_eq!(uitslag.unwrap(), eigen());
        if !als_root {
            assert_eq!(record_op_schijf(map.path()).handtekening, eigen());
            geblokkeerd(voer(map.path(), &server));
        }
    }

    #[cfg(unix)]
    fn rechten(map: &Path, modus: u32) {
        fs::set_permissions(map, std::os::unix::fs::PermissionsExt::from_mode(modus)).unwrap();
    }

    // Ook wie de grendel heeft, overschrijft nooit een bestaand record.
    #[test]
    fn openstaand_schrijven_overschrijft_nooit_een_record() {
        let map = map_met_record();
        let voor = record_op_schijf(map.path());
        let ander = Record::nieuw(&Signature::from(EERDER), 1, 1, &WALLET, &ONTVANGER, 1);
        geblokkeerd(Grendel::neem(map.path()).unwrap().schrijf(&ander));
        assert_eq!(record_op_schijf(map.path()), voor);
    }

    // B2. Herstart: niets in het geheugen, zelfde map. Geen enkel verzoek.
    #[test]
    fn openstaand_na_onbekend_blijft_geblokkeerd_ook_na_herstart() {
        let map = verse_map();
        let server = node_met_status(json!([null]));
        assert!(matches!(voer(map.path(), &server), Err(ExecuteError::BevestigingOnbekend(_))));
        assert_eq!(keer(&server, "sendTransaction"), 1);
        let na_herstart = node_met_status(status("finalized", None));
        let tekst = geblokkeerd(voer(map.path(), &na_herstart));
        assert!(tekst.lines().any(|r| r == eigen()), "{tekst}");
        assert!(na_herstart.verzoeken().is_empty());
        assert_eq!(
            info(map.path()).unwrap(),
            OpenstaandInfo::Openstaand {
                handtekening: eigen(),
                wallet: WALLET.to_string(),
                tijdstip: record_op_schijf(map.path()).tijdstip
            }
        );
    }

    // Crash tussen schrijven en versturen: het record staat er, er is niets
    // verstuurd. Geblokkeerd, tot de controle bewijst dat het niet kan landen.
    #[test]
    fn openstaand_crash_tussen_schrijven_en_versturen() {
        let map = map_met_record();
        let server = node_met_status(status("finalized", None));
        geblokkeerd(voer(map.path(), &server));
        assert!(server.verzoeken().is_empty());
        assert_eq!(controle(map.path(), &keten(Keten::default())).uitkomst, Uitkomst::NietUitgevoerd);
        assert_eq!(voer(map.path(), &server).unwrap(), eigen());
    }

    // Crash vóór het hernoemen: er is niets verstuurd en niets blokkeert.
    #[test]
    fn openstaand_restant_van_tijdelijk_bestand_blokkeert_niet() {
        let map = verse_map();
        fs::write(map.path().join(TIJDELIJK_BESTAND), "half rec").unwrap();
        assert_eq!(info(map.path()).unwrap(), OpenstaandInfo::Geen);
        let server = node_met_status(json!([null]));
        assert!(matches!(voer(map.path(), &server), Err(ExecuteError::BevestigingOnbekend(_))));
        assert_eq!(record_op_schijf(map.path()).handtekening, eigen());
    }

    // B2. Acht aanroepen tegelijk op dezelfde map: één verzending.
    #[test]
    fn openstaand_gelijktijdige_aanroepen_versturen_een_keer() {
        let map = verse_map();
        let server = node_met_status(json!([null]));
        let start = std::sync::Barrier::new(8);
        let uitslagen: Vec<_> = std::thread::scope(|s| {
            let draden: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        voer(map.path(), &server)
                    })
                })
                .collect();
            draden.into_iter().map(|d| d.join().unwrap()).collect()
        });
        let onbekend = uitslagen.iter().filter(|r| matches!(r, Err(ExecuteError::BevestigingOnbekend(_)))).count();
        let geweigerd = uitslagen.iter().filter(|r| matches!(r, Err(ExecuteError::Geblokkeerd(_)))).count();
        assert_eq!((onbekend, geweigerd), (1, 7), "{uitslagen:?}");
        // De geweigerde aanroepen deden geen enkel verzoek.
        for methode in ["getBalance", "getLatestBlockhash", "sendTransaction"] {
            assert_eq!(keer(&server, methode), 1, "{methode}");
        }
    }

    // Tijdens een uitvoering kan niemand het record weghalen of controleren.
    #[test]
    fn openstaand_grendel_blijft_dicht_tijdens_de_uitvoering() {
        let map = verse_map();
        let pogingen = Arc::new(Mutex::new(Vec::new()));
        let (pad, logboek) = (map.path().to_path_buf(), pogingen.clone());
        let server = node(move |m| {
            logboek.lock().unwrap().push((
                m.to_string(),
                geef_vrij(&pad, &eigen()[..8]).is_err(),
                controleer(&pad, || Err("mag niet zo ver komen".to_string())).err().map(|e| format!("{e:?}")),
            ));
            if m == "getSignatureStatuses" { met_slot(1, status("finalized", None)) } else { verzenden(m) }
        });
        assert_eq!(voer(map.path(), &server).unwrap(), eigen());
        let pogingen = pogingen.lock().unwrap();
        assert_eq!(pogingen.len(), 4);
        for (methode, vrijgave_geweigerd, controlefout) in pogingen.iter() {
            assert!(vrijgave_geweigerd, "{methode}");
            assert!(controlefout.as_ref().is_some_and(|f| f.contains("Er loopt al")), "{methode}: {controlefout:?}");
        }
    }

    // Het kindproces van de test hieronder; zonder die variabele doet dit niets.
    #[test]
    fn openstaand_hulpproces_houdt_de_grendel() {
        let Some(map) = std::env::var_os("OPENSTAAND_TESTMAP").map(PathBuf::from) else { return };
        let _grendel = Grendel::neem(&map).unwrap();
        fs::write(map.join("bezet"), "").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    // Een kopie van de handle (zoals in een kindproces dat net start) houdt de
    // grendel niet vast nadat hij is losgelaten.
    #[test]
    fn openstaand_grendel_is_direct_vrij_ondanks_een_kopie_van_de_handle() {
        let map = verse_map();
        let grendel = Grendel::neem(map.path()).unwrap();
        let _kopie = grendel.bestand.try_clone().unwrap();
        geblokkeerd(Grendel::neem(map.path()).map(|_| ()));
        drop(grendel);
        assert!(Grendel::neem(map.path()).is_ok());
    }

    // Twee processen van de app op dezelfde map: het tweede verstuurt niets.
    // Wordt het eerste hard gestopt, dan is de grendel vanzelf weer vrij.
    #[test]
    fn openstaand_grendel_geldt_tussen_processen_en_valt_vrij_na_een_crash() {
        let map = verse_map();
        let mut kind = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "openstaand::tests::openstaand_hulpproces_houdt_de_grendel"])
            .env("OPENSTAAND_TESTMAP", map.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let begin = std::time::Instant::now();
        while !map.path().join("bezet").exists() && begin.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let server = node_met_status(status("finalized", None));
        let tijdens = voer(map.path(), &server);
        let verzoeken = server.verzoeken().len();
        kind.kill().unwrap();
        kind.wait().unwrap();
        assert!(geblokkeerd(tijdens).contains("Er loopt al"));
        assert_eq!(verzoeken, 0);
        assert_eq!(voer(map.path(), &server).unwrap(), eigen());
    }

    // B2. Beschadigd, afgebroken, aangepast of onbekend: blokkeert, geen verzoek.
    #[test]
    fn openstaand_onleesbaar_record_blokkeert() {
        let goed = serde_json::to_value(nep_record()).unwrap();
        let anders = |veld: &str, waarde: Value| {
            let mut v = goed.clone();
            v[veld] = waarde;
            v.to_string().into_bytes()
        };
        // Klopt vanbinnen, maar met een onbekende versie of onzinnige sleutels.
        let herzegeld = |bewerk: fn(&mut Record)| {
            let mut r = nep_record();
            bewerk(&mut r);
            r.controle = r.bereken_controle();
            serde_json::to_vec(&r).unwrap()
        };
        let tekst = goed.to_string();
        let mut gevallen = vec![
            vec![],
            b"{}".to_vec(),
            b"null".to_vec(),
            vec![0; 200],
            tekst.as_bytes()[..tekst.len() - 1].to_vec(),
            [tekst.as_bytes(), b"x"].concat(),
            anders("lastValidBlockHeight", json!(150)),
            anders("actionNonce", json!(8)),
            anders("tijdstip", json!(1)),
            anders("wallet", json!(ONTVANGER.to_string())),
            anders("handtekening", json!(Signature::from([0x66; 64]).to_string())),
            anders("extra", json!(1)),
            anders("ontvanger", json!(WALLET.to_string())),
            anders("ontvanger", Value::Null),
            anders("bedragLamports", json!(BEDRAG + 1)),
            RECORD_VERSIE_1.replace("1150", "1149").into_bytes(),
            herzegeld(|r| r.versie = 3),
            herzegeld(|r| r.versie = 1),
            herzegeld(|r| r.ontvanger = None),
            herzegeld(|r| r.bedrag_lamports = None),
            herzegeld(|r| (r.ontvanger, r.bedrag_lamports) = (None, None)),
            herzegeld(|r| r.ontvanger = Some("geen adres".to_string())),
            herzegeld(|r| r.wallet = "geen adres".to_string()),
            herzegeld(|r| r.handtekening = "kort".to_string()),
        ];
        gevallen.push([tekst.as_bytes(), &vec![b' '; 5000]].concat());
        for inhoud in gevallen {
            let map = verse_map();
            fs::write(map.path().join(RECORDBESTAND), &inhoud).unwrap();
            let naam = String::from_utf8_lossy(&inhoud[..inhoud.len().min(400)]).to_string();
            let server = node_met_status(status("finalized", None));
            geblokkeerd(voer(map.path(), &server));
            geblokkeerd(controleer(map.path(), || client_voor_url(server.url.clone())));
            assert!(server.verzoeken().is_empty(), "{naam}");
            assert!(matches!(info(map.path()), Ok(OpenstaandInfo::Onleesbaar { .. })), "{naam}");
            assert_eq!(fs::read(map.path().join(RECORDBESTAND)).unwrap(), inhoud, "ongewijzigd laten");
        }
        // Geen gewoon bestand: een map, en een koppeling naar niets.
        let map = verse_map();
        fs::create_dir(map.path().join(RECORDBESTAND)).unwrap();
        geblokkeerd(voer(map.path(), &node_met_status(json!([null]))));
        #[cfg(unix)]
        {
            let map = verse_map();
            std::os::unix::fs::symlink("bestaat-niet", map.path().join(RECORDBESTAND)).unwrap();
            geblokkeerd(voer(map.path(), &node_met_status(json!([null]))));
        }
    }

    // Een named pipe op de plek van het record: blokkeert, zonder te blijven
    // hangen op het lezen.
    #[cfg(unix)]
    #[test]
    fn openstaand_named_pipe_blokkeert_zonder_te_hangen() {
        let map = verse_map();
        assert!(std::process::Command::new("mkfifo").arg(map.path().join(RECORDBESTAND)).status().unwrap().success());
        let (zender, ontvanger) = std::sync::mpsc::channel();
        let pad = map.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = zender.send(lees(&pad));
        });
        let stand = ontvanger.recv_timeout(Duration::from_secs(5)).expect("lees() blijft hangen");
        assert!(matches!(stand, Stand::Onleesbaar(_)), "{stand:?}");
    }

    // De datamap verdwijnt terwijl de app draait, met het record erin: alles
    // weigert, met het pad, en niets maakt de map opnieuw aan. Ook niet als iets
    // anders (WebKit gebruikt dezelfde map) hem daarna leeg terugzet.
    #[test]
    fn openstaand_verdwenen_datamap_verstuurt_niets() {
        let ouder = tempfile::tempdir().unwrap();
        let map = ouder.path().join("a").join("datamap");
        maak_datamap(&map).unwrap();
        Grendel::neem(&map).unwrap().schrijf(&nep_record()).unwrap();
        let server = node_met_status(status("finalized", None));
        let weigert_alles = || {
            opslagfout_met(voer(&map, &server), &map);
            opslagfout_met(controleer(&map, || client_voor_url(server.url.clone())), &map);
            opslagfout_met(geef_vrij(&map, &eigen()[..8]), &map);
            opslagfout_met(info(&map), &map);
            assert!(server.verzoeken().is_empty());
        };
        fs::remove_dir_all(&map).unwrap();
        weigert_alles();
        assert!(!map.exists(), "de map is opnieuw aangemaakt");
        fs::create_dir(&map).unwrap();
        weigert_alles();
        assert_eq!(fs::read_dir(&map).unwrap().count(), 0);
        // Pas een nieuwe start maakt hem weer bruikbaar.
        maak_datamap(&map).unwrap();
        assert_eq!(voer(&map, &server).unwrap(), eigen());
    }

    // Verdwijnt hij halverwege een uitvoering, dan wordt er ook niet verstuurd.
    #[test]
    fn openstaand_datamap_verdwijnt_tijdens_de_uitvoering() {
        let map = verse_map();
        let pad = map.path().to_path_buf();
        let server = node(move |m| {
            if m == "getLatestBlockhash" {
                fs::remove_dir_all(&pad).unwrap();
            }
            verzenden(m)
        });
        assert!(matches!(voer(map.path(), &server), Err(ExecuteError::OpslagFout(_))));
        assert_eq!(server.verzoeken(), ["getBalance", "getLatestBlockhash"]);
        assert!(!map.path().exists());
    }

    // Opnieuw starten laat een bestaand record staan.
    #[test]
    fn openstaand_starten_laat_het_record_staan() {
        let map = map_met_record();
        let voor = record_op_schijf(map.path());
        maak_datamap(map.path()).unwrap();
        assert_eq!(record_op_schijf(map.path()), voor);
    }

    // De map wordt op precies één plek aangemaakt, en die draait bij het starten.
    #[test]
    fn openstaand_brontest_datamap_alleen_bij_het_starten() {
        let productie = |bron: &'static str| bron.split("#[cfg(test)]\nmod tests").next().unwrap();
        let bronnen = [include_str!("openstaand.rs"), include_str!("fee_payer.rs"), include_str!("execute.rs"), include_str!("lib.rs")];
        let alles = bronnen.map(productie).concat();
        for (tekst, keer) in [("create_dir", 1), (".create(true)", 0), ("maak_datamap(", 2), ("bij_start(", 2)] {
            assert_eq!(alles.matches(tekst).count(), keer, "{tekst}");
        }
        let lib = include_str!("lib.rs");
        let begin = lib.find(".setup(|app| {").expect("geen setup");
        assert!(lib[begin..].lines().take(3).any(|r| r.trim() == "openstaand::bij_start(app.handle());"));
    }

    // Een record zonder leesrecht is geen "geen record". Twee leesplekken: het
    // bestand zelf (fs::read) en het opvragen van de gegevens (symlink_metadata,
    // dat faalt als de map geen zoekrecht heeft).
    #[cfg(unix)]
    #[test]
    fn openstaand_record_zonder_leesrecht_blokkeert() {
        let map = map_met_record();
        let pad = map.path().join(RECORDBESTAND);
        rechten(&pad, 0o000);
        if fs::read(&pad).is_ok() {
            return; // root mag altijd lezen; dan valt er niets te testen
        }
        let server = node_met_status(status("finalized", None));
        geblokkeerd(voer(map.path(), &server));
        geblokkeerd(controleer(map.path(), || client_voor_url(server.url.clone())));
        assert!(server.verzoeken().is_empty());
        assert!(matches!(info(map.path()), Ok(OpenstaandInfo::Onleesbaar { .. })));
        geblokkeerd(geef_vrij(map.path(), &eigen()[..8]));
        rechten(&pad, 0o600);
        assert_eq!(record_op_schijf(map.path()).handtekening, eigen());

        rechten(map.path(), 0o600);
        let (stand, getoond, uitslag) = (lees(map.path()), info(map.path()), voer(map.path(), &server));
        rechten(map.path(), 0o700);
        assert!(matches!(stand, Stand::Onleesbaar(_)), "{stand:?}");
        assert!(matches!(getoond, Ok(OpenstaandInfo::Onleesbaar { .. })), "{getoond:?}");
        assert!(uitslag.is_err());
        assert!(server.verzoeken().is_empty());
    }

    // Het kindproces van de test hieronder; zonder die variabele doet dit niets.
    #[test]
    fn openstaand_hulpproces_neemt_een_vreemde_grendel() {
        let Some(map) = std::env::var_os("OPENSTAAND_GRENDELMAP").map(PathBuf::from) else { return };
        let start = maak_datamap(&map).is_ok();
        let uitslag = match Grendel::neem(&map) {
            Err(ExecuteError::OpslagFout(tekst)) => tekst,
            andere => format!("onverwacht: {:?}", andere.map(|_| "grendel genomen")),
        };
        fs::write(map.join("uitslag"), format!("{start} {uitslag}")).unwrap();
    }

    // Geen gewoon bestand op de plek van de grendel: een fout met het pad. In
    // een eigen proces met een tijdsgrens van buitenaf, want openen van een named
    // pipe om te schrijven wacht op een lezer.
    #[cfg(unix)]
    #[test]
    fn openstaand_vreemde_grendel_geeft_een_fout_zonder_te_hangen() {
        use std::os::unix::fs::symlink;
        type Maak = fn(&Path);
        let gevallen: [(&str, Maak); 4] = [
            ("named pipe", |p| assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success())),
            ("map", |p| fs::create_dir(p).unwrap()),
            ("symlink naar een bestand", |p| {
                fs::write(p.with_file_name("doel"), "").unwrap();
                symlink("doel", p).unwrap();
            }),
            ("symlink naar niets", |p| symlink("bestaat-niet", p).unwrap()),
        ];
        let mut fouten = Vec::new();
        for (naam, maak) in gevallen {
            let map = tempfile::tempdir().unwrap();
            let pad = map.path().join(GRENDELBESTAND);
            maak(&pad);
            let mut kind = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "openstaand::tests::openstaand_hulpproces_neemt_een_vreemde_grendel"])
                .env("OPENSTAAND_GRENDELMAP", map.path())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let begin = std::time::Instant::now();
            while kind.try_wait().unwrap().is_none() && begin.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let hangt = kind.try_wait().unwrap().is_none();
            let _ = kind.kill();
            kind.wait().unwrap();
            let uitslag = fs::read_to_string(map.path().join("uitslag")).unwrap_or_default();
            if map.path().join("bestaat-niet").exists() {
                fouten.push(format!("{naam}: door de symlink heen aangemaakt"));
            }
            if hangt || !uitslag.starts_with(&format!("true {}", pad.display())) || !uitslag.contains("geen gewoon bestand") {
                fouten.push(format!("{naam}: hangt={hangt}, uitslag={uitslag:?}"));
            }
        }
        assert!(fouten.is_empty(), "{fouten:#?}");
    }

    // B3. Elke uitkomst van versturen en bevestigen, en wat er met het record
    // gebeurt.
    #[test]
    fn openstaand_record_na_elke_uitkomst() {
        let preflight = |err: Value| {
            loopback::ok(&json!({ "jsonrpc": "2.0", "id": loopback::ID,
                "error": { "code": -32002, "message": "nep", "data": { "err": err, "logs": [] } } }).to_string())
        };
        let klaar = || met_slot(1, status("finalized", None));
        let gevallen: Vec<(&str, String, String, &str, bool)> = vec![
            ("bevestigd", result(json!(eigen())), klaar(), "Ok", false),
            ("mislukt op de keten", result(json!(eigen())), met_slot(1, status("finalized", instructiefout())), "TransactieMislukt", false),
            ("geweigerd in preflight", preflight(instructiefout().unwrap()), klaar(), "RpcError", false),
            ("geweigerd met -32602", fout(-32602), klaar(), "RpcError", false),
            ("onduidelijk verstuurd, wel bevestigd", fout(-32603), klaar(), "Ok", false),
            ("geen status", result(json!(eigen())), met_slot(1, json!([null])), "BevestigingOnbekend", true),
            ("alleen confirmed", result(json!(eigen())), met_slot(1, status("confirmed", None)), "BevestigingOnbekend", true),
            ("mislukt, maar alleen confirmed", result(json!(eigen())), met_slot(1, status("confirmed", instructiefout())), "BevestigingOnbekend", true),
            ("status onleesbaar", result(json!(eigen())), loopback::ok("[]"), "BevestigingOnbekend", true),
            ("onduidelijk verstuurd, geen status", fout(-32603), met_slot(1, json!([null])), "BevestigingOnbekend", true),
            ("blockhash onbekend bij de node", preflight(json!("BlockhashNotFound")), met_slot(1, json!([null])), "BevestigingOnbekend", true),
            ("HTTP 429 bij versturen", loopback::http("429 Too Many Requests", "", ""), met_slot(1, json!([null])), "BevestigingOnbekend", true),
            (
                "error als array",
                loopback::ok(r#"{"id":"@ID@","error":[-32602,"x"]}"#),
                met_slot(1, json!([null])),
                "BevestigingOnbekend",
                true,
            ),
        ];
        for (naam, verstuur, status, soort, blijft) in gevallen {
            let map = verse_map();
            zet_eerdere_betaling(map.path());
            let server = node(move |m| match m {
                "sendTransaction" => verstuur.clone(),
                "getSignatureStatuses" => status.clone(),
                _ => verzenden(m),
            });
            let uitslag = voer(map.path(), &server);
            assert!(format!("{uitslag:?}").trim_start_matches("Err(").starts_with(soort), "{naam}: {uitslag:?}");
            assert_eq!(lees(map.path()) != Stand::Geen, blijft, "{naam}");
            // Alleen een geslaagde betaling vervangt de vorige.
            assert_eq!(laatste(map.path()), if soort == "Ok" { eigen() } else { eerder() }, "{naam}");
            assert_eq!(keer(&server, "sendTransaction"), 1, "{naam}");
        }
    }

    // Een fout vóór het vastleggen laat geen record achter.
    #[test]
    fn openstaand_fout_voor_het_versturen_laat_geen_record_achter() {
        for faalt in ["getBalance", "getLatestBlockhash"] {
            let map = verse_map();
            let server = node(move |m| if m == faalt { fout(-32603) } else { verzenden(m) });
            assert!(matches!(voer(map.path(), &server), Err(ExecuteError::RpcError(_))));
            assert_eq!((lees(map.path()), keer(&server, "sendTransaction")), (Stand::Geen, 0), "{faalt}");
        }
    }

    // B5. Een keten waar de transactie verlopen is en de nonce onveranderd.
    struct Keten {
        slot: u64,
        hoogte: u64,
        status: String,
        wallet_slot: u64,
        eigenaar: Pubkey,
        nonce: u64,
    }

    impl Default for Keten {
        fn default() -> Self {
            Keten {
                slot: 5000,
                hoogte: GELDIG_TOT + 1,
                status: met_slot(5000, json!([null])),
                wallet_slot: 5000,
                eigenaar: SPANKWALLET_PROGRAM_ID,
                nonce: NONCE,
            }
        }
    }

    fn walletdata(nonce: u64) -> Vec<u8> {
        [&[0u8; 148][..], &[0], &[0; 8], &[0], &nonce.to_le_bytes()].concat()
    }

    fn keten(k: Keten) -> loopback::Server {
        node(move |m| match m {
            "getEpochInfo" => result(json!({ "epoch": 1, "slotIndex": 1, "slotsInEpoch": 432000,
                "absoluteSlot": k.slot, "blockHeight": k.hoogte, "transactionCount": 1 })),
            "getSignatureStatuses" => k.status.clone(),
            "getAccountInfo" => met_slot(k.wallet_slot, json!({
                "lamports": 1, "data": [STANDARD.encode(walletdata(k.nonce)), "base64"],
                "owner": k.eigenaar.to_string(), "executable": false, "rentEpoch": 0, "space": 166,
            })),
            _ => fout(-32601),
        })
    }

    fn controle(map: &Path, server: &loopback::Server) -> Controleuitslag {
        controleer(map, || client_voor_url(server.url.clone())).unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn openstaand_controle_niet_uitgevoerd_wist_het_record() {
        let map = map_met_record();
        zet_eerdere_betaling(map.path());
        let server = keten(Keten::default());
        let u = controle(map.path(), &server);
        assert_eq!(u.uitkomst, Uitkomst::NietUitgevoerd);
        assert_eq!(laatste(map.path()), eerder());
        assert!(u.melding.starts_with("Niet uitgevoerd"), "{}", u.melding);
        assert!(u.melding.lines().any(|r| r == eigen()), "{}", u.melding);
        assert_eq!(lees(map.path()), Stand::Geen);
        // De volgorde is het bewijs: hoogte, dan status, dan de nonce.
        assert_eq!(server.verzoeken(), ["getEpochInfo", "getSignatureStatuses", "getAccountInfo"]);
        // Zonder record: geen verzoeken.
        assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::Geen);
        assert_eq!(server.verzoeken().len(), 3);
    }

    #[test]
    fn openstaand_controle_finalized_wist_het_record() {
        for (fout, uitkomst, tekst) in [
            (None, Uitkomst::Bevestigd, "definitief bevestigd"),
            (instructiefout(), Uitkomst::Mislukt, "0x1771"),
        ] {
            let map = map_met_record();
            zet_eerdere_betaling(map.path());
            // Ook als de blokhoogte nog laag is: een definitieve status volstaat.
            let server = keten(Keten { hoogte: 1, status: met_slot(1, status("finalized", fout)), ..Default::default() });
            let u = controle(map.path(), &server);
            assert_eq!(u.uitkomst, uitkomst);
            assert_eq!(laatste(map.path()), if uitkomst == Uitkomst::Bevestigd { eigen() } else { eerder() });
            assert!(u.melding.contains(tekst) && u.melding.contains(&eigen()), "{}", u.melding);
            assert_eq!(lees(map.path()), Stand::Geen);
        }
    }

    // Elke andere tak: geen uitsluitsel, het record blijft precies zoals het was.
    #[test]
    fn openstaand_controle_zonder_bewijs_laat_het_record_staan() {
        let d = Keten::default;
        let gevallen: Vec<(&str, Keten, &str)> = vec![
            ("kan nog landen (op de grens)", Keten { hoogte: GELDIG_TOT, ..d() }, "kan nog landen"),
            ("statusnode loopt achter", Keten { status: met_slot(4999, json!([null])), ..d() }, "de status gaf loopt achter"),
            ("walletnode loopt achter", Keten { wallet_slot: 4999, ..d() }, "de wallet gaf loopt achter"),
            ("nonce verhoogd", Keten { nonce: NONCE + 1, ..d() }, "mogelijk is de transactie toch uitgevoerd"),
            ("nonce lager", Keten { nonce: NONCE - 1, ..d() }, "action_nonce van de wallet is veranderd"),
            ("andere eigenaar", Keten { eigenaar: ONTVANGER, ..d() }, "niet van het Spankwallet-programma"),
            ("alleen confirmed", Keten { status: met_slot(5000, status("confirmed", None)), ..d() }, "laatst gezien"),
            ("confirmed met fout", Keten { status: met_slot(5000, status("confirmed", instructiefout())), ..d() }, "laatst gezien"),
            ("processed", Keten { status: met_slot(5000, status("processed", None)), ..d() }, "laatst gezien"),
            ("geen geschiedenis op de node", Keten { status: fout(-32011), ..d() }, "statusopvraag mislukt"),
            ("lege statuslijst", Keten { status: met_slot(5000, json!([])), ..d() }, "statuslijst met 0 elementen"),
        ];
        for (naam, k, tekst) in gevallen {
            let map = map_met_record();
            zet_eerdere_betaling(map.path());
            let voor = record_op_schijf(map.path());
            let u = controle(map.path(), &keten(k));
            assert_eq!(laatste(map.path()), eerder(), "{naam}");
            assert_eq!(u.uitkomst, Uitkomst::Onbekend, "{naam}: {}", u.melding);
            assert!(u.melding.contains(tekst), "{naam}: {}", u.melding);
            assert_eq!(record_op_schijf(map.path()), voor, "{naam}");
        }
        // Een verzoek dat mislukt, of een wallet die er niet is.
        for (methode, antwoord, tekst) in [
            ("getEpochInfo", fout(-32005), "de blokhoogte is niet op te vragen"),
            ("getAccountInfo", fout(-32016), "de wallet is niet te lezen"),
            ("getAccountInfo", met_slot(5000, Value::Null), "de wallet is niet te lezen"),
        ] {
            let map = map_met_record();
            let achter = keten(d());
            let url = achter.url.clone();
            let server = node(move |m| if m == methode { antwoord.clone() } else { doorgeven(&url, m) });
            let u = controle(map.path(), &server);
            assert_eq!(u.uitkomst, Uitkomst::Onbekend, "{methode}: {}", u.melding);
            assert!(u.melding.contains(tekst), "{methode}: {}", u.melding);
            assert_ne!(lees(map.path()), Stand::Geen);
        }
        // Te korte walletdata.
        let map = map_met_record();
        let server = node(|m| match m {
            "getAccountInfo" => met_slot(5000, json!({ "lamports": 1, "data": ["AAAA", "base64"],
                "owner": SPANKWALLET_PROGRAM_ID.to_string(), "executable": false, "rentEpoch": 0, "space": 3 })),
            "getEpochInfo" => result(json!({ "epoch": 1, "slotIndex": 1, "slotsInEpoch": 1, "absoluteSlot": 5000, "blockHeight": 9999 })),
            _ => met_slot(5000, json!([null])),
        });
        assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::Onbekend);
        assert_ne!(lees(map.path()), Stand::Geen);
    }

    // Een client die niet op finalized staat, kan niets bewijzen.
    #[test]
    fn openstaand_controle_eist_een_client_op_finalized() {
        let map = map_met_record();
        let server = keten(Keten::default());
        let confirmed = serde_json::from_value(json!({ "commitment": "confirmed" })).unwrap();
        let u = controleer(map.path(), || Ok(RpcClient::new_with_commitment(server.url.clone(), confirmed))).unwrap();
        assert_eq!(u.uitkomst, Uitkomst::Onbekend);
        assert!(server.verzoeken().is_empty());
        assert_ne!(lees(map.path()), Stand::Geen);
    }

    // Zonder blokhoogte telt een definitieve status nog steeds.
    #[test]
    fn openstaand_controle_finalized_zonder_blokhoogte() {
        let map = map_met_record();
        let server = node(|m| if m == "getSignatureStatuses" { met_slot(1, status("finalized", None)) } else { fout(-32005) });
        assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::Bevestigd);
        assert_eq!(lees(map.path()), Stand::Geen);
    }

    // Vraagt het antwoord van een andere nepnode op.
    fn doorgeven(url: &str, methode: &str) -> String {
        let rpc = client_voor_url(url.to_string()).unwrap();
        let verzoek = match methode {
            "getEpochInfo" => solana_rpc_client::api::request::RpcRequest::GetEpochInfo,
            "getSignatureStatuses" => solana_rpc_client::api::request::RpcRequest::GetSignatureStatuses,
            _ => solana_rpc_client::api::request::RpcRequest::GetAccountInfo,
        };
        result(rpc.send::<Value>(verzoek, json!([])).unwrap())
    }

    // Wat er precies gevraagd wordt: geschiedenis aan, finalized, en
    // minContextSlot gelijk aan het slot van de blokhoogte.
    #[test]
    fn openstaand_controle_stelt_de_juiste_vragen() {
        let map = map_met_record();
        let parameters = Arc::new(Mutex::new(Vec::new()));
        let logboek = parameters.clone();
        let achter = keten(Keten::default());
        let url = achter.url.clone();
        let server = loopback::start(move |m, _, s| {
            logboek.lock().unwrap().push(s.params.clone());
            s.antwoord(&doorgeven(&url, m));
        });
        assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::NietUitgevoerd);
        let p = parameters.lock().unwrap();
        assert_eq!(p[0], json!([{ "commitment": "finalized" }]));
        assert_eq!(p[1], json!([[eigen()], { "searchTransactionHistory": true }]));
        assert_eq!(p[2][0], json!(WALLET.to_string()));
        assert_eq!((&p[2][1]["commitment"], &p[2][1]["minContextSlot"]), (&json!("finalized"), &json!(5000)));
    }

    // Zonder RPC-client (geen sleutel in de build) blijft alles staan.
    #[test]
    fn openstaand_controle_zonder_rpc_laat_het_record_staan() {
        let map = map_met_record();
        assert!(matches!(controleer(map.path(), || Err("geen sleutel".to_string())), Err(ExecuteError::RpcError(_))));
        assert_ne!(lees(map.path()), Stand::Geen);
    }

    // B6. Vrijgeven: alleen met precies de eerste 8 tekens.
    #[test]
    fn openstaand_vrijgeven_eist_de_eerste_acht_tekens() {
        let map = map_met_record();
        let h = eigen();
        let fout = [
            "", " ", &h[..7], &h[..9], &h, &h[1..9], &h[h.len() - 8..], &h[..8].to_lowercase(), &h[..8].to_uppercase(),
            &format!(" {}", &h[..8]), &format!("{} ", &h[..8]), VRIJGAVETEKST,
        ].map(str::to_string);
        for bevestiging in fout {
            let tekst = geblokkeerd(geef_vrij(map.path(), &bevestiging));
            assert!(tekst.contains("eerste 8 tekens"), "{tekst}");
            assert!(!tekst.contains(&h[..8]), "de melding verklapt de tekens niet: {tekst}");
            assert_eq!(record_op_schijf(map.path()).handtekening, h, "{bevestiging:?}");
        }
        zet_eerdere_betaling(map.path());
        geef_vrij(map.path(), &h[..8]).unwrap();
        assert_eq!(lees(map.path()), Stand::Geen);
        assert_eq!(laatste(map.path()), eerder());
        // Er is niets meer om vrij te geven.
        geef_vrij(map.path(), "").unwrap();
        assert_eq!(voer(map.path(), &node_met_status(status("finalized", None))).unwrap(), h);
    }

    #[test]
    fn openstaand_vrijgeven_van_onleesbaar_record_eist_het_woord() {
        let map = verse_map();
        fs::write(map.path().join(RECORDBESTAND), "kapot").unwrap();
        for bevestiging in ["", "vrijgeven", "VRIJGEVE", "VRIJGEVEN ", &eigen()[..8]] {
            geblokkeerd(geef_vrij(map.path(), bevestiging));
            assert!(matches!(lees(map.path()), Stand::Onleesbaar(_)), "{bevestiging:?}");
        }
        geef_vrij(map.path(), "VRIJGEVEN").unwrap();
        assert_eq!(lees(map.path()), Stand::Geen);
    }

    // Lukt het wissen niet, dan is dat een fout en geen "klaar".
    #[test]
    fn openstaand_wissen_mislukt_is_een_fout() {
        let map = verse_map();
        fs::create_dir_all(map.path().join(RECORDBESTAND).join("bezet")).unwrap();
        assert!(matches!(geef_vrij(map.path(), VRIJGAVETEKST), Err(ExecuteError::OpslagFout(_))));
        assert!(matches!(lees(map.path()), Stand::Onleesbaar(_)));
    }

    // De vorm die de interface leest (desktop/src/openstaandeTransactie.ts).
    #[test]
    fn openstaand_json_voor_de_interface() {
        let j = |i: OpenstaandInfo| serde_json::to_value(i).unwrap();
        assert_eq!(j(OpenstaandInfo::Geen), json!({ "soort": "geen" }));
        assert_eq!(
            j(OpenstaandInfo::Openstaand { handtekening: "h".into(), wallet: "w".into(), tijdstip: 3 }),
            json!({ "soort": "openstaand", "handtekening": "h", "wallet": "w", "tijdstip": 3 })
        );
        assert_eq!(j(OpenstaandInfo::Onleesbaar { reden: "r".into() }), json!({ "soort": "onleesbaar", "reden": "r" }));
        let u = Controleuitslag { uitkomst: Uitkomst::NietUitgevoerd, melding: "m".into() };
        assert_eq!(serde_json::to_value(u).unwrap(), json!({ "uitkomst": "nietUitgevoerd", "melding": "m" }));
        for (fout, soort) in [(ExecuteError::Geblokkeerd("t".into()), "Geblokkeerd"), (ExecuteError::OpslagFout("t".into()), "OpslagFout")] {
            assert_eq!(serde_json::to_value(fout).unwrap(), json!({ "kind": soort, "message": "t" }));
        }
    }

    // §209. De inhoud van de laatste betaling, zoals de interface hem krijgt.
    #[test]
    fn betaling_na_succes_en_na_statuscontrole() {
        let via_controle = map_met_record();
        controle(via_controle.path(), &node_met_status(status("finalized", None)));
        let via_uitvoering = verse_map();
        assert_eq!(laatste_info(via_uitvoering.path()).unwrap(), LaatsteBetalingInfo::Geen);
        voer(via_uitvoering.path(), &node_met_status(status("finalized", None))).unwrap();
        let nu = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        for map in [via_controle, via_uitvoering] {
            let j = serde_json::to_value(laatste_info(map.path()).unwrap()).unwrap();
            let tijdstip = j["tijdstip"].as_u64().unwrap();
            assert!((nu - 60..=nu).contains(&tijdstip), "{tijdstip}");
            assert_eq!(
                j,
                json!({ "soort": "betaling", "handtekening": eigen(), "wallet": WALLET.to_string(),
                    "ontvanger": ONTVANGER.to_string(), "bedragLamports": "1000000", "tijdstip": tijdstip })
            );
            assert_eq!(lees(map.path()), Stand::Geen);
            assert!(!map.path().join(TIJDELIJK_BETALINGBESTAND).exists());
        }
        assert_eq!(serde_json::to_value(LaatsteBetalingInfo::Geen).unwrap(), json!({ "soort": "geen" }));
        assert_eq!(
            serde_json::to_value(LaatsteBetalingInfo::Onleesbaar { reden: "r".into() }).unwrap(),
            json!({ "soort": "onleesbaar", "reden": "r" })
        );
    }

    // Een record van vóór §209 blokkeert, is te controleren en vrij te geven, en
    // levert bij Bevestigd ook een laatste betaling op, zonder ontvanger en bedrag.
    #[test]
    fn betaling_record_van_versie_1_blijft_leesbaar_en_blokkeert() {
        let oude_map = || {
            let map = verse_map();
            fs::write(map.path().join(RECORDBESTAND), RECORD_VERSIE_1).unwrap();
            map
        };
        let map = oude_map();
        let server = node_met_status(status("finalized", None));
        assert!(geblokkeerd(voer(map.path(), &server)).contains(&eigen()));
        assert!(server.verzoeken().is_empty());
        assert_eq!(
            info(map.path()).unwrap(),
            OpenstaandInfo::Openstaand { handtekening: eigen(), wallet: WALLET.to_string(), tijdstip: 1_766_400_000 }
        );
        assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::Bevestigd);
        assert_eq!(
            serde_json::to_value(laatste_info(map.path()).unwrap()).unwrap(),
            json!({ "soort": "betaling", "handtekening": eigen(), "wallet": WALLET.to_string(),
                "ontvanger": null, "bedragLamports": null, "tijdstip": 1_766_400_000 })
        );
        let map = oude_map();
        assert_eq!(controle(map.path(), &keten(Keten::default())).uitkomst, Uitkomst::NietUitgevoerd);
        let map = oude_map();
        geef_vrij(map.path(), &eigen()[..8]).unwrap();
        assert_eq!(lees(map.path()), Stand::Geen);
    }

    // Het kindproces van de test hieronder; zonder die variabele doet dit niets.
    #[test]
    fn betaling_hulpproces_stopt_halverwege() {
        let Some(map) = std::env::var_os("OPENSTAAND_STOPMAP").map(PathBuf::from) else { return };
        let server = node_met_status(status("finalized", None));
        if std::env::var_os("OPENSTAAND_STOPCONTROLE").is_some() {
            controle(&map, &server);
        } else {
            voer(&map, &server).unwrap();
        }
    }

    // De invariant: na een crash op elk moment na het versturen toont de
    // herstarte app het openstaande record of deze betaling, nooit geen van
    // beide. Het proces stopt echt, op elk stoppunt in de code.
    #[test]
    fn betaling_crash_op_elk_stoppunt() {
        // (statuscontrole, stoppunt, record staat er nog, deze betaling is bewaard)
        let gevallen = [
            (false, RECORDBESTAND, false, false), // nog niet verstuurd
            (false, "verstuurd", true, false),
            (false, "bevestigd", true, false),
            (false, BETALINGBESTAND, true, false),
            (false, "bewaard", true, true),
            (false, "gewist", false, true),
            (true, "bevestigd", true, false),
            (true, BETALINGBESTAND, true, false),
            (true, "bewaard", true, true),
            (true, "gewist", false, true),
        ];
        for (bij_controle, plek, open, bewaard) in gevallen {
            let naam = format!("controle={bij_controle}, {plek}");
            let map = if bij_controle { map_met_record() } else { verse_map() };
            zet_eerdere_betaling(map.path());
            let mut kind = std::process::Command::new(std::env::current_exe().unwrap());
            kind.args(["--exact", "openstaand::tests::betaling_hulpproces_stopt_halverwege"])
                .env("OPENSTAAND_STOPMAP", map.path())
                .env("OPENSTAAND_STOPPUNT", plek)
                .stdout(std::process::Stdio::null());
            if bij_controle {
                kind.env("OPENSTAAND_STOPCONTROLE", "1");
            }
            assert_eq!(kind.status().unwrap().code(), Some(STOPCODE), "{naam}: niet op het stoppunt gestopt");

            // Herstart.
            maak_datamap(map.path()).unwrap();
            assert_eq!(laatste(map.path()), if bewaard { eigen() } else { eerder() }, "{naam}");
            assert_eq!(lees(map.path()) != Stand::Geen, open, "{naam}");
            assert!(open || bewaard || plek == RECORDBESTAND, "{naam}: geen van beide");
            if open {
                let server = node_met_status(status("finalized", None));
                assert_eq!(record_op_schijf(map.path()).handtekening, eigen(), "{naam}");
                geblokkeerd(voer(map.path(), &server));
                assert_eq!(controle(map.path(), &server).uitkomst, Uitkomst::Bevestigd, "{naam}");
                assert_eq!((laatste(map.path()), lees(map.path())), (eigen(), Stand::Geen), "{naam}");
            }
        }
    }

    // Bewaren lukt niet: de betaling blijft geslaagd, het record blijft staan en
    // Execute blijft uit, bij de uitvoering en bij de statuscontrole.
    #[test]
    fn betaling_bewaren_mislukt_houdt_het_record_en_is_geen_fout() {
        let map = verse_map();
        zet_eerdere_betaling(map.path());
        let bezet = map.path().join(TIJDELIJK_BETALINGBESTAND);
        fs::create_dir_all(bezet.join("bezet")).unwrap();
        let server = node_met_status(status("finalized", None));
        assert_eq!(voer(map.path(), &server).unwrap(), eigen());
        let blijft = || {
            assert_eq!(record_op_schijf(map.path()).handtekening, eigen());
            assert_eq!(laatste(map.path()), eerder());
        };
        blijft();
        geblokkeerd(voer(map.path(), &server));
        let u = controle(map.path(), &server);
        assert_eq!(u.uitkomst, Uitkomst::Bevestigd);
        assert!(u.melding.starts_with("De transactie is uitgevoerd en definitief bevestigd."), "{}", u.melding);
        assert!(u.melding.contains("Execute blijft uit") && u.melding.lines().any(|r| r == eigen()), "{}", u.melding);
        blijft();
        fs::remove_dir_all(bezet).unwrap();
        controle(map.path(), &server);
        assert_eq!((laatste(map.path()), lees(map.path())), (eigen(), Stand::Geen));
    }

    // Hernoemd, maar de map niet naar schijf te krijgen: na stroomuitval kan de
    // betaling weg zijn, dus het record moet blijven.
    #[cfg(unix)]
    #[test]
    fn betaling_fsync_fout_van_de_map_houdt_het_record() {
        let map = verse_map();
        let pad = map.path().to_path_buf();
        let server = node(move |m| match m {
            "getSignatureStatuses" => {
                rechten(&pad, 0o300);
                met_slot(1, status("finalized", None))
            }
            _ => verzenden(m),
        });
        let uitslag = voer(map.path(), &server);
        let als_root = File::open(map.path()).is_ok();
        rechten(map.path(), 0o700);
        assert_eq!(uitslag.unwrap(), eigen());
        if !als_root {
            assert_eq!(record_op_schijf(map.path()).handtekening, eigen());
        }
    }

    // Bewaard, maar het record is niet te wissen: ook dat is geen fout.
    #[test]
    fn betaling_wissen_mislukt_na_bewaren_is_geen_fout() {
        for bij_controle in [false, true] {
            let map = if bij_controle { map_met_record() } else { verse_map() };
            let pad = map.path().join(RECORDBESTAND);
            let server = node(move |m| {
                if m != "getSignatureStatuses" {
                    return verzenden(m);
                }
                fs::remove_file(&pad).unwrap();
                fs::create_dir(&pad).unwrap();
                met_slot(1, status("finalized", None))
            });
            if bij_controle {
                let u = controle(map.path(), &server);
                assert_eq!(u.uitkomst, Uitkomst::Bevestigd);
                assert!(u.melding.contains("Execute blijft uit"), "{}", u.melding);
            } else {
                assert_eq!(voer(map.path(), &server).unwrap(), eigen());
            }
            assert_eq!(laatste(map.path()), eigen());
            assert!(matches!(lees(map.path()), Stand::Onleesbaar(_)));
        }
    }

    // Onleesbaar: melden met het pad, en niet blokkeren. De volgende betaling
    // vervangt het bestand.
    #[test]
    fn betaling_onleesbaar_bestand_blokkeert_niet() {
        let goed = serde_json::to_value(Betaling::uit(&nep_record())).unwrap();
        let anders = |veld: &str, waarde: Value| {
            let mut v = goed.clone();
            v[veld] = waarde;
            v.to_string().into_bytes()
        };
        let mut andere_versie = Betaling::uit(&nep_record());
        andere_versie.versie = 2;
        andere_versie.controle = andere_versie.bereken_controle();
        let gevallen = [
            vec![],
            b"kapot".to_vec(),
            anders("bedragLamports", json!(1)),
            anders("ontvanger", json!(WALLET.to_string())),
            anders("wallet", json!(ONTVANGER.to_string())),
            anders("handtekening", json!(eerder())),
            anders("tijdstip", json!(1)),
            anders("extra", json!(1)),
            serde_json::to_vec(&andere_versie).unwrap(),
            [goed.to_string().as_bytes(), &vec![b' '; 5000]].concat(),
        ];
        for inhoud in gevallen {
            let map = verse_map();
            let pad = map.path().join(BETALINGBESTAND);
            fs::write(&pad, &inhoud).unwrap();
            let naam = String::from_utf8_lossy(&inhoud[..inhoud.len().min(400)]).to_string();
            match laatste_info(map.path()) {
                Ok(LaatsteBetalingInfo::Onleesbaar { reden }) => assert!(reden.contains(&pad.display().to_string()), "{reden}"),
                andere => panic!("{naam}: {andere:?}"),
            }
            assert_eq!(info(map.path()).unwrap(), OpenstaandInfo::Geen);
            assert_eq!(voer(map.path(), &node_met_status(status("finalized", None))).unwrap(), eigen());
            assert_eq!((laatste(map.path()), lees(map.path())), (eigen(), Stand::Geen), "{naam}");
        }
    }

    // Geen gewoon bestand: melden zonder te hangen of een koppeling te volgen.
    // Zonder datamap een fout, geen "geen betaling".
    #[cfg(unix)]
    #[test]
    fn betaling_geen_gewoon_bestand_of_geen_datamap() {
        type Maak = fn(&Path);
        let gevallen: [Maak; 3] = [
            |p| assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success()),
            |p| fs::create_dir(p).unwrap(),
            |p| {
                fs::write(p.with_file_name("doel"), serde_json::to_vec(&Betaling::uit(&nep_record())).unwrap()).unwrap();
                std::os::unix::fs::symlink("doel", p).unwrap();
            },
        ];
        for maak in gevallen {
            let map = verse_map();
            maak(&map.path().join(BETALINGBESTAND));
            let (zender, ontvanger) = std::sync::mpsc::channel();
            let pad = map.path().to_path_buf();
            std::thread::spawn(move || zender.send(laatste_info(&pad)));
            let antwoord = ontvanger.recv_timeout(Duration::from_secs(5)).expect("laatste_info() blijft hangen");
            assert!(matches!(&antwoord, Ok(LaatsteBetalingInfo::Onleesbaar { reden }) if reden.contains("geen gewoon bestand")), "{antwoord:?}");
        }
        let leeg = tempfile::tempdir().unwrap();
        opslagfout_met(laatste_info(leeg.path()), leeg.path());
    }

    // §209 C. Twee handtekeningen van 5.000 lamports: 9.999 is te weinig, 10.000
    // is genoeg.
    #[test]
    fn fee_payer_drempel_is_tienduizend_lamports() {
        for (saldo, genoeg) in [(9_999u64, false), (10_000, true)] {
            let map = verse_map();
            let server = node(move |m| match m {
                "getBalance" => met_slot(1, json!(saldo)),
                "getSignatureStatuses" => met_slot(1, status("finalized", None)),
                _ => verzenden(m),
            });
            let uitslag = voer(map.path(), &server);
            if genoeg {
                assert_eq!(uitslag.unwrap(), eigen());
            } else {
                assert!(matches!(uitslag, Err(ExecuteError::InsufficientFeePayerBalance)), "{uitslag:?}");
                assert_eq!(server.verzoeken(), ["getBalance"]);
            }
        }
    }

    // Een commando dat op een van de drie plekken ontbreekt, werkt pas in de
    // echte app niet.
    #[test]
    fn openstaand_commandos_zijn_overal_aangemeld() {
        for naam in ["openstaande_transactie", "controleer_openstaande_transactie", "geef_openstaande_transactie_vrij", "laatste_betaling"] {
            assert!(include_str!("lib.rs").contains(&format!("openstaand::{naam},")), "lib.rs: {naam}");
            assert!(include_str!("../build.rs").contains(&format!("\"{naam}\"")), "build.rs: {naam}");
            let recht = format!("\"allow-{}\"", naam.replace('_', "-"));
            assert!(include_str!("../capabilities/default.json").contains(&recht), "default.json: {recht}");
        }
    }
}
