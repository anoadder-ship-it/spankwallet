// execute_action: Rust-poort van client/src/execute.ts, samengevoegd met de
// fee-payer-Stronghold-integratie (fee_payer.rs) en de challenge-/secp256r1-
// modules. Tweestaps-invoke()-patroon (Tauri-migratie-ontwerp,
// Stronghold-deelplan punt 4): prepare_execute_challenge berekent het
// challenge dat de webview aan navigator.credentials.get() moet aanbieden;
// execute_action herberekent dat challenge ONAFHANKELIJK uit dezelfde
// meegestuurde parameters en verifieert de respons daartegen VOORDAT er een
// transactie gebouwd/verstuurd wordt - dit is precies de defense-in-depth
// die het hoofdplan (punt 1) beschrijft: een gecompromitteerde webview kan
// de kaart-tekst proberen te vervalsen, maar niet meer zelf bepalen welke
// transactie daadwerkelijk verstuurd wordt.

use crate::challenge::{action_nonce_le_bytes, build_expected_challenge, read_action_nonce, SPANKWALLET_PROGRAM_ID};
use crate::fee_payer::{fee_payer_pubkey, sign_with_fee_payer, FeePayerError, FeePayerState};
use crate::openstaand::{gegevensmap, stoppunt, Grendel, Record};
use crate::rpc::{rpc_client, rpc_error_text};
use crate::secp256r1::{build_secp256r1_instruction, der_signature_to_raw_low_s};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use solana_rpc_client::api::client_error::{Error as ClientError, ErrorKind as ClientErrorKind};
use solana_rpc_client::api::config::{RpcAccountInfoConfig, UiAccountEncoding};
use solana_rpc_client::api::request::RpcError;
use solana_rpc_client::api::response::{TransactionConfirmationStatus, TransactionError};
use solana_rpc_client::rpc_client::RpcClient;
use solana_sdk::{
    account::Account,
    hash::Hash,
    instruction::{AccountMeta, Instruction},
    message::Message,
    pubkey::Pubkey,
    signature::Signature,
    sysvar,
    transaction::Transaction,
};
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tauri::{AppHandle, State};

const EXECUTE_DISCRIMINATOR: [u8; 8] = [0x82, 0xdd, 0xf2, 0x9a, 0x0d, 0xc1, 0xbd, 0x1d];

// §196: teksten gaan bij het serialiseren en in Debug door de RPC-foutfilter,
// zoals bij FeePayerError.
#[derive(Serialize)]
#[serde(tag = "kind", content = "message")]
pub enum ExecuteError {
    InvalidPubkey(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    ChallengeMismatch,
    FeePayerNotUnlocked,
    InsufficientFeePayerBalance,
    RpcError(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    Internal(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    // §206: uitkomst b (transactiefout op de commitment van de client) en d
    // (mogelijk al uitgevoerd). De tekst bevat de volledige handtekening.
    TransactieMislukt(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    BevestigingOnbekend(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    // §207: geweigerd door een openstaande transactie of een lopende
    // uitvoering, en niet verstuurd omdat het record niet te schrijven was.
    Geblokkeerd(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
    OpslagFout(#[serde(serialize_with = "crate::rpc::serialize_redacted")] String),
}

impl std::fmt::Debug for ExecuteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecuteError::InvalidPubkey(text) => crate::rpc::debug_redacted(f, "InvalidPubkey", text),
            ExecuteError::ChallengeMismatch => f.write_str("ChallengeMismatch"),
            ExecuteError::FeePayerNotUnlocked => f.write_str("FeePayerNotUnlocked"),
            ExecuteError::InsufficientFeePayerBalance => f.write_str("InsufficientFeePayerBalance"),
            ExecuteError::RpcError(text) => crate::rpc::debug_redacted(f, "RpcError", text),
            ExecuteError::Internal(text) => crate::rpc::debug_redacted(f, "Internal", text),
            ExecuteError::TransactieMislukt(text) => crate::rpc::debug_redacted(f, "TransactieMislukt", text),
            ExecuteError::BevestigingOnbekend(text) => crate::rpc::debug_redacted(f, "BevestigingOnbekend", text),
            ExecuteError::Geblokkeerd(text) => crate::rpc::debug_redacted(f, "Geblokkeerd", text),
            ExecuteError::OpslagFout(text) => crate::rpc::debug_redacted(f, "OpslagFout", text),
        }
    }
}

impl From<crate::fee_payer::FeePayerError> for ExecuteError {
    fn from(e: crate::fee_payer::FeePayerError) -> Self {
        match e {
            crate::fee_payer::FeePayerError::NotSetUp => ExecuteError::FeePayerNotUnlocked,
            // §196/§197: de Debug-vorm (`Io("...")`, `Internal("...")`), die
            // zelf al gefilterd is, gaat hier nog een keer als geheel door de
            // filter. Dat is niet altijd dezelfde tekst als de Debug-vorm.
            // Debug schrijft sommige tekens als een reeks ASCII-tekens zonder
            // URL-einde, en dan eindigt een URL daar niet meer: regeleinde
            // (`\n`), carriage return (`\r`), tab (`\t`), form feed
            // (`\u{c}`), en elk niet-ASCII-teken dat Debug als `\u{…}`
            // schrijft (bijvoorbeeld U+0085, U+200B, U+0301). Een spatie,
            // `"`, `'` en een leesbaar niet-ASCII-teken zoals `é` blijven een
            // URL-einde. Een query die na zo'n teken in dezelfde URL-reeks
            // volgt, wordt hier dus ook verborgen (`?[verborgen]`); soms
            // verbergt deze tekst iets meer.
            other => ExecuteError::Internal(crate::rpc::redact_rpc_error_text(&format!("{other:?}"))),
        }
    }
}

fn derive_vault_pda(wallet_pda: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"vault", wallet_pda.as_ref()], &SPANKWALLET_PROGRAM_ID).0
}

fn derive_passkeys_pda(wallet_pda: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"passkeys", wallet_pda.as_ref()], &SPANKWALLET_PROGRAM_ID).0
}

fn derive_spend_window_pda(wallet_pda: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"spend_window", wallet_pda.as_ref()], &SPANKWALLET_PROGRAM_ID).0
}

// §208: de execute-instructie, los van netwerk en ondertekening zodat hij te
// vergelijken is met de browser-client en met struct Execute in
// programs/spankwallet/src/instructions.rs. Volgorde en schrijfbaar volgen die
// struct. spend_window gaat altijd mee, ook als het account niet bestaat.
fn build_execute_instruction(
    wallet: &Pubkey,
    recipient: &Pubkey,
    amount_lamports: u64,
    action_nonce: u64,
    client_data_json: &[u8],
) -> Instruction {
    let mut data = Vec::with_capacity(8 + 8 + 8 + 4 + client_data_json.len());
    data.extend_from_slice(&EXECUTE_DISCRIMINATOR);
    data.extend_from_slice(&amount_lamports.to_le_bytes());
    data.extend_from_slice(&action_nonce_le_bytes(action_nonce));
    data.extend_from_slice(&(client_data_json.len() as u32).to_le_bytes());
    data.extend_from_slice(client_data_json);

    Instruction {
        program_id: SPANKWALLET_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(*wallet, false),
            AccountMeta::new(derive_vault_pda(wallet), false),
            AccountMeta::new(derive_spend_window_pda(wallet), false),
            AccountMeta::new(*recipient, false),
            AccountMeta::new_readonly(derive_passkeys_pda(wallet), false),
            AccountMeta::new_readonly(sysvar::instructions::ID, false),
        ],
        data,
    }
}

fn parse_pubkey(label: &str, value: &str) -> Result<Pubkey, ExecuteError> {
    Pubkey::from_str(value).map_err(|_| ExecuteError::InvalidPubkey(format!("{label}: '{value}' is geen geldig Solana-adres")))
}

fn build_execute_payload(action_nonce: u64, recipient: &Pubkey, amount_lamports: u64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8 + 32 + 8);
    payload.extend_from_slice(&action_nonce_le_bytes(action_nonce));
    payload.extend_from_slice(recipient.as_ref());
    payload.extend_from_slice(&amount_lamports.to_le_bytes());
    payload
}

// §205: zelfde verzoek als RpcClient::get_account in solana-rpc-client 3.1.14
// (get_account_with_commitment: base64+zstd, commitment van de client), maar
// decode() gebeurt hier: daar staat een expect, die bij een kapot of vijandig
// antwoord in paniek raakt. Teksten zoals in 2.3.13 (AccountNotFound).
fn lees_account(rpc: &RpcClient, pubkey: &Pubkey) -> Result<Account, ExecuteError> {
    lees_account_vanaf(rpc, pubkey, None).map(|(account, _)| account)
}

// §207: geeft ook het slot van het antwoord. Met `vanaf` weigert een node die
// nog niet zo ver is; de aanroeper controleert het slot ook zelf.
pub(crate) fn lees_account_vanaf(rpc: &RpcClient, pubkey: &Pubkey, vanaf: Option<u64>) -> Result<(Account, u64), ExecuteError> {
    let config = RpcAccountInfoConfig {
        encoding: Some(UiAccountEncoding::Base64Zstd),
        commitment: Some(rpc.commitment()),
        data_slice: None,
        min_context_slot: vanaf,
    };
    let antwoord = rpc
        .get_ui_account_with_config(pubkey, config)
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;
    let slot = antwoord.context.slot;
    let ui_account = antwoord
        .value
        .ok_or_else(|| ExecuteError::RpcError(format!("AccountNotFound: pubkey={pubkey}")))?;
    ui_account
        .decode()
        .map(|account| (account, slot))
        .ok_or_else(|| ExecuteError::RpcError(format!("AccountNotFound: pubkey={pubkey}: account niet te decoderen")))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareExecuteChallengeResult {
    pub challenge_b64url: String,
    pub action_nonce: u64,
}

#[tauri::command]
pub fn prepare_execute_challenge(
    wallet_pda: String,
    recipient: String,
    amount_lamports: u64,
) -> Result<PrepareExecuteChallengeResult, ExecuteError> {
    let wallet_pubkey = parse_pubkey("wallet_pda", &wallet_pda)?;
    let recipient_pubkey = parse_pubkey("recipient", &recipient)?;

    let rpc = rpc_client().map_err(ExecuteError::RpcError)?;
    let account = lees_account(&rpc, &wallet_pubkey)?;
    let action_nonce = read_action_nonce(&account.data).map_err(ExecuteError::Internal)?;

    let payload = build_execute_payload(action_nonce, &recipient_pubkey, amount_lamports);
    let challenge = build_expected_challenge(&wallet_pubkey, b"execute", &payload);

    Ok(PrepareExecuteChallengeResult {
        challenge_b64url: URL_SAFE_NO_PAD.encode(challenge),
        action_nonce,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteActionInput {
    pub wallet_pda: String,
    pub recipient: String,
    pub amount_lamports: u64,
    pub action_nonce: u64,
    /// Base64url, exact zoals credential.response.clientDataJSON - raw bytes.
    pub client_data_json_b64url: String,
    pub authenticator_data_b64url: String,
    /// DER-gecodeerde ECDSA-handtekening, exact zoals credential.response.signature.
    pub signature_der_b64url: String,
    /// 33-byte gecomprimeerde secp256r1-publieke sleutel van de passkey die
    /// tekende (niet noodzakelijk de owner_passkey - kan elke geregistreerde
    /// additional_passkey zijn, zelfde als de browser-client).
    pub passkey_compressed_pubkey_b64url: String,
}

#[derive(Serialize)]
pub struct ExecuteActionResult {
    pub signature: String,
}

#[tauri::command]
pub fn execute_action(
    app: AppHandle,
    input: ExecuteActionInput,
    fee_payer_state: State<'_, FeePayerState>,
) -> Result<ExecuteActionResult, ExecuteError> {
    let betaler = Betaler {
        adres: &|| fee_payer_pubkey(&fee_payer_state),
        onderteken: &|bericht| sign_with_fee_payer(&fee_payer_state, bericht),
    };
    voer_uit(&gegevensmap(&app)?, input, rpc_client, betaler, STANDAARD_BEVESTIGTIJDEN)
}

// §209: 5.000 lamports per handtekening, en dat zijn er twee: die van de
// fee-payer en die in de secp256r1-instructie. Op de lokale validator (§208)
// ging er per betaling precies 10.000 af.
pub(crate) const TRANSACTIEKOSTEN_LAMPORTS: u64 = 2 * 5_000;

// De fee-payer, los van Tauri en Stronghold, zodat voer_uit te testen is.
pub(crate) struct Betaler<'a> {
    pub adres: &'a dyn Fn() -> Result<String, FeePayerError>,
    pub onderteken: &'a dyn Fn(Vec<u8>) -> Result<[u8; 64], FeePayerError>,
}

pub(crate) fn voer_uit(
    map: &Path,
    input: ExecuteActionInput,
    maak_rpc: impl FnOnce() -> Result<RpcClient, String>,
    betaler: Betaler<'_>,
    tijden: Bevestigtijden,
) -> Result<ExecuteActionResult, ExecuteError> {
    // §207: eerst de grendel, dan pas kijken of er een record is, en de grendel
    // vasthouden tot de uitkomst verwerkt is. Zo kunnen twee aanroepen (of twee
    // processen) niet allebei "geen record" zien en versturen.
    let grendel = Grendel::neem(map)?;
    grendel.weiger_bij_record()?;

    let wallet_pubkey = parse_pubkey("wallet_pda", &input.wallet_pda)?;
    let recipient_pubkey = parse_pubkey("recipient", &input.recipient)?;

    let client_data_json = URL_SAFE_NO_PAD
        .decode(&input.client_data_json_b64url)
        .map_err(|e| ExecuteError::Internal(format!("client_data_json base64url: {e}")))?;
    let authenticator_data = URL_SAFE_NO_PAD
        .decode(&input.authenticator_data_b64url)
        .map_err(|e| ExecuteError::Internal(format!("authenticator_data base64url: {e}")))?;
    let signature_der = URL_SAFE_NO_PAD
        .decode(&input.signature_der_b64url)
        .map_err(|e| ExecuteError::Internal(format!("signature base64url: {e}")))?;
    let passkey_compressed_pubkey: [u8; 33] = URL_SAFE_NO_PAD
        .decode(&input.passkey_compressed_pubkey_b64url)
        .map_err(|e| ExecuteError::Internal(format!("passkey pubkey base64url: {e}")))?
        .try_into()
        .map_err(|_| ExecuteError::Internal("passkey-publieke-sleutel moet 33 bytes zijn".to_string()))?;

    // --- Onafhankelijke challenge-herberekening: de kern van de
    // defense-in-depth-laag (hoofdplan punt 1). Gebruikt UITSLUITEND de
    // parameters die de webview meestuurt, nooit een door de webview zelf
    // "al geverifieerd" beweerde waarde. ---
    let payload = build_execute_payload(input.action_nonce, &recipient_pubkey, input.amount_lamports);
    let expected_challenge = build_expected_challenge(&wallet_pubkey, b"execute", &payload);

    let client_data: serde_json::Value = serde_json::from_slice(&client_data_json)
        .map_err(|e| ExecuteError::Internal(format!("clientDataJSON is geen geldige JSON: {e}")))?;
    let actual_challenge_b64url = client_data
        .get("challenge")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ExecuteError::Internal("clientDataJSON.challenge ontbreekt".to_string()))?;
    let expected_challenge_b64url = URL_SAFE_NO_PAD.encode(expected_challenge);
    if actual_challenge_b64url != expected_challenge_b64url {
        return Err(ExecuteError::ChallengeMismatch);
    }

    // --- signed_message = authenticatorData || SHA256(clientDataJSON) -
    // gewone SHA-256 (niet Keccak, zie challenge.rs's doc-comment voor het
    // onderscheid) - dit IS wat de secp256r1-precompile daadwerkelijk
    // verifieert. ---
    let client_data_hash = solana_sdk::hash::hashv(&[&client_data_json]);
    let mut signed_message = Vec::with_capacity(authenticator_data.len() + 32);
    signed_message.extend_from_slice(&authenticator_data);
    signed_message.extend_from_slice(client_data_hash.as_ref());

    let raw_signature = der_signature_to_raw_low_s(&signature_der).map_err(ExecuteError::Internal)?;
    let secp256r1_ix = build_secp256r1_instruction(&passkey_compressed_pubkey, &signed_message, &raw_signature);

    let execute_ix = build_execute_instruction(
        &wallet_pubkey,
        &recipient_pubkey,
        input.amount_lamports,
        input.action_nonce,
        &client_data_json,
    );

    let fee_payer_pubkey_str = (betaler.adres)()?;
    let fee_payer_pubkey_parsed = parse_pubkey("fee_payer", &fee_payer_pubkey_str)?;

    let rpc = maak_rpc().map_err(ExecuteError::RpcError)?;
    let fee_payer_balance = rpc
        .get_balance(&fee_payer_pubkey_parsed)
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;
    // Een grove, vroege controle; de node rekent de echte fee na.
    if fee_payer_balance < TRANSACTIEKOSTEN_LAMPORTS {
        return Err(ExecuteError::InsufficientFeePayerBalance);
    }

    // §207: hash en lastValidBlockHeight uit één antwoord, dus van dezelfde
    // bank: de hoogte hoort bij precies deze hash, ook als de node achterloopt.
    let (recent_blockhash, last_valid_block_height): (Hash, u64) = rpc
        .get_latest_blockhash_with_commitment(rpc.commitment())
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;

    let message = Message::new_with_blockhash(
        &[secp256r1_ix, execute_ix],
        Some(&fee_payer_pubkey_parsed),
        &recent_blockhash,
    );
    let message_bytes = message.serialize();
    let fee_payer_signature_bytes = (betaler.onderteken)(message_bytes)?;

    let mut transaction = Transaction::new_unsigned(message);
    transaction.signatures = vec![Signature::from(fee_payer_signature_bytes)];

    let record = Record::nieuw(
        &eigen_handtekening(&transaction)?,
        last_valid_block_height,
        input.action_nonce,
        &wallet_pubkey,
        &recipient_pubkey,
        input.amount_lamports,
    );
    grendel.schrijf(&record)?;
    let uitkomst = verstuur_en_bevestig(&rpc, &transaction, tijden);
    // Lukt het bewaren of wissen niet, dan blijft Execute uit; de interface vraagt
    // na elke uitvoering de stand opnieuw op en toont dat. De uitkomst zelf
    // blijft de uitkomst: een geslaagde betaling mag geen fout lijken.
    if uitkomst.is_ok() {
        let _ = grendel.rond_betaling_af(&record);
    } else if staat_vast(&uitkomst) {
        let _ = grendel.wis();
    }
    let signature = uitkomst?;

    Ok(ExecuteActionResult {
        signature: signature.to_string(),
    })
}

// §206: versturen en bevestigen, in plaats van send_and_confirm_transaction
// van solana-rpc-client 3.1.14. Die vraagt de status met `result.value[0]`
// (paniek bij een lege lijst, nadat de transactie al verstuurd is), heeft een
// statuslus zonder tijdsgrens en breekt af op de eerste fout bij een
// statusopvraag. In al die gevallen kan de transactie al uitgevoerd zijn,
// terwijl de gebruiker een fout ziet en opnieuw goedkeurt: dubbele betaling.
//
// Eén keer versturen (het transport in rpc_sender.rs herhaalt niets), daarna de
// status opvragen tot er uitsluitsel is of de tijdsgrens is bereikt. Of de
// blockhash nog geldig is, wordt bewust niet gevraagd: een achterlopende node
// geeft daar een verkeerd antwoord op, ook voor een verse blockhash.
//
// Vier uitkomsten:
// a. bevestigd op de commitment van de client, zonder fout: Ok(handtekening);
// b. status met een transactiefout op die commitment: TransactieMislukt;
// c. de server weigert bij het versturen (zie beoordeel_verzendfout): RpcError;
// d. al het andere: BevestigingOnbekend, met de volledige handtekening.

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bevestigtijden {
    pub interval: Duration,
    pub tijdsgrens: Duration,
}

pub(crate) const STANDAARD_BEVESTIGTIJDEN: Bevestigtijden = Bevestigtijden {
    interval: Duration::from_millis(500),
    tijdsgrens: Duration::from_secs(60),
};

// §207: alleen bij een vaststaande uitkomst verdwijnt het record: a, b en c.
// RpcError geeft verstuur_en_bevestig uitsluitend bij een weigering (c).
fn staat_vast(uitkomst: &Result<Signature, ExecuteError>) -> bool {
    matches!(uitkomst, Ok(_) | Err(ExecuteError::TransactieMislukt(_) | ExecuteError::RpcError(_)))
}

enum Verzendfout {
    // c: de server heeft de transactie niet doorgestuurd.
    Geweigerd(String),
    // Preflight zegt "AlreadyProcessed": de transactie bestaat al; pollen.
    AlVerwerkt,
    // Onbekend of de transactie de server bereikte; pollen.
    Onbekend(String),
}

// JSON-RPC-foutcodes die als weigering gelden. In Agave 4.1.2 (rpc/src/rpc.rs,
// send_transaction) komt elke fout vóór het doorsturen, en geeft
// sendTransaction van deze lijst alleen -32602 en -32016; de andere staan erin
// voor nodes met een andere versie. Tussen de app en Agave kan een proxy staan,
// dus elke code buiten de lijst (bijvoorbeeld -32603) en elke fout zonder
// JSON-RPC-antwoord (time-out, verbroken verbinding, HTTP-status, ongeldig
// antwoord, afwijkende handtekening) geldt als onbekend. Bewust niet in de
// lijst: -32005 (node niet gezond), dat zegt iets over de node en niet over de
// transactie.
const WEIGERCODES_VOOR_DOORSTUREN: [i64; 6] = [
    -32003, // handtekening klopt niet
    -32006, // precompilecontrole mislukt
    -32013, // aantal handtekeningen klopt niet
    -32015, // transactieversie niet ondersteund
    -32016, // minimale context-slot niet bereikt
    -32602, // ongeldige parameters (transactie niet te decoderen)
];
const PREFLIGHT_MISLUKT: i64 = -32002;

fn beoordeel_verzendfout(fout: &ClientError) -> Verzendfout {
    let tekst = rpc_error_text(fout);
    let ClientErrorKind::RpcError(RpcError::RpcResponseError { code, .. }) = fout.kind() else {
        return Verzendfout::Onbekend(tekst);
    };
    if *code == PREFLIGHT_MISLUKT {
        // Alleen een gelezen preflightresultaat met een transactiefout telt als
        // weigering; zonder leesbare data is niet te zien wat er misging.
        return match fout.kind().get_transaction_error() {
            Some(TransactionError::AlreadyProcessed) => Verzendfout::AlVerwerkt,
            // Een achterlopende node kent een verse blockhash nog niet; dat
            // zegt niets over de transactie.
            Some(TransactionError::BlockhashNotFound) => Verzendfout::Onbekend(tekst),
            Some(_) => Verzendfout::Geweigerd(tekst),
            None => Verzendfout::Onbekend(tekst),
        };
    }
    if WEIGERCODES_VOOR_DOORSTUREN.contains(code) {
        Verzendfout::Geweigerd(tekst)
    } else {
        Verzendfout::Onbekend(tekst)
    }
}

pub(crate) enum Statusronde {
    // Status op de vereiste commitment: Ok (a) of de transactiefout (b).
    Klaar(Result<(), String>),
    // De node kent geen status; `slot` is het slot van het antwoord.
    GeenStatus { slot: u64 },
    // Er is een status, maar onder de vereiste commitment.
    NogNiet(String),
    // Deze opvraag gaf geen bruikbaar antwoord.
    Fout(String),
}

// Het type van de status (TransactionStatus) en van de commitment worden hier
// niet genoemd: ze zijn alleen bereikbaar via crates die geen directe
// afhankelijkheid zijn. De commitment komt steeds van de client zelf
// (rpc.commitment(); standaard finalized).
pub(crate) fn vraag_status(rpc: &RpcClient, handtekening: &Signature, met_geschiedenis: bool) -> Statusronde {
    let commitment = rpc.commitment();
    let handtekeningen = std::slice::from_ref(handtekening);
    let antwoord = if met_geschiedenis {
        rpc.get_signature_statuses_with_history(handtekeningen)
    } else {
        rpc.get_signature_statuses(handtekeningen)
    };
    let (slot, lijst) = match antwoord {
        Ok(antwoord) => (antwoord.context.slot, antwoord.value),
        Err(e) => return Statusronde::Fout(format!("statusopvraag mislukt: {}", rpc_error_text(&e))),
    };
    if lijst.len() != 1 {
        return Statusronde::Fout(format!("statuslijst met {} elementen, verwacht 1", lijst.len()));
    }
    let Some(Some(status)) = lijst.into_iter().next() else {
        return Statusronde::GeenStatus { slot };
    };
    if status.err.is_some() != status.status.is_err() {
        return Statusronde::Fout("status en err in het antwoord spreken elkaar tegen".to_string());
    }
    // Strenger dan satisfies_commitment, dat bij finalized alleen naar
    // `confirmations` kijkt: een meegestuurde confirmationStatus moet het
    // niveau ook halen. Een tegenstrijdig antwoord blijft zo "nog niet".
    let haalt_commitment = status.satisfies_commitment(commitment)
        && match (&status.confirmation_status, commitment.is_finalized()) {
            (Some(niveau), true) => *niveau == TransactionConfirmationStatus::Finalized,
            _ => true,
        };
    if !haalt_commitment {
        return Statusronde::NogNiet(format!(
            "laatst gezien: {:?} in slot {}{}",
            status.confirmation_status(),
            status.slot,
            if status.err.is_some() { ", met transactiefout" } else { "" }
        ));
    }
    match status.err {
        None => Statusronde::Klaar(Ok(())),
        Some(fout) => Statusronde::Klaar(Err(fout.to_string())),
    }
}

fn bevestiging_onbekend(handtekening: &Signature, reden: &str) -> ExecuteError {
    // De handtekening staat vóór de reden en op een eigen regel: de RPC-
    // foutfilter knipt na een URL tot aan witruimte, en een base58-
    // handtekening heeft geen streepje of `%`, dus geen sleutelvorm.
    ExecuteError::BevestigingOnbekend(format!(
        "Bevestiging onbekend: de transactie is mogelijk al uitgevoerd. \
         De app bewaart deze handtekening, ook na herstarten, en Execute blijft \
         uit tot de uitkomst vaststaat. Controleer de status:\n{handtekening}\n(reden: {reden})"
    ))
}

fn transactie_mislukt(handtekening: &Signature, niveau: &str, fout: &str) -> ExecuteError {
    ExecuteError::TransactieMislukt(format!("Transactie mislukt (status {niveau}): {fout}. Handtekening:\n{handtekening}"))
}

fn eigen_handtekening(transactie: &Transaction) -> Result<Signature, ExecuteError> {
    match transactie.signatures.first() {
        Some(h) if *h != Signature::default() => Ok(*h),
        _ => Err(ExecuteError::Internal("transactie is niet ondertekend".to_string())),
    }
}

pub(crate) fn verstuur_en_bevestig(
    rpc: &RpcClient,
    transactie: &Transaction,
    tijden: Bevestigtijden,
) -> Result<Signature, ExecuteError> {
    // De handtekening is vóór het versturen bekend; die wordt gevolgd, niet
    // wat de server teruggeeft.
    let handtekening = eigen_handtekening(transactie)?;
    let niveau = format!("{:?}", rpc.commitment().commitment);
    let start = Instant::now();

    let verzendnotitie = match rpc.send_transaction(transactie) {
        Ok(_) => None,
        Err(e) => match beoordeel_verzendfout(&e) {
            Verzendfout::Geweigerd(tekst) => return Err(ExecuteError::RpcError(tekst)),
            Verzendfout::AlVerwerkt => Some("de server meldde AlreadyProcessed".to_string()),
            Verzendfout::Onbekend(tekst) => Some(format!("geen duidelijk antwoord: {tekst}")),
        },
    };
    stoppunt("verstuurd");
    let onbekend = |reden: String| {
        let reden = match &verzendnotitie {
            Some(notitie) => format!("{reden}; bij versturen: {notitie}"),
            None => reden,
        };
        bevestiging_onbekend(&handtekening, &reden)
    };

    loop {
        let reden = match vraag_status(rpc, &handtekening, false) {
            Statusronde::Klaar(Ok(())) => return Ok(handtekening),
            Statusronde::Klaar(Err(fout)) => return Err(transactie_mislukt(&handtekening, &niveau, &fout)),
            Statusronde::GeenStatus { .. } => "nog geen status".to_string(),
            Statusronde::NogNiet(tekst) | Statusronde::Fout(tekst) => tekst,
        };
        let verstreken = start.elapsed();
        if verstreken >= tijden.tijdsgrens {
            return Err(onbekend(format!("geen bevestiging op {niveau} binnen {:?}; {reden}", tijden.tijdsgrens)));
        }
        std::thread::sleep(tijden.interval.min(tijden.tijdsgrens.saturating_sub(verstreken)));
    }
}

// §205: lees_account met de ingebouwde nepclient van solana-rpc-client (geen
// netwerk). Vaste nepsleutels en nepdata.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use solana_rpc_client::api::{client_error::Result as ClientResult, request::RpcRequest};
    use solana_rpc_client::rpc_client::{Mocks, RpcClientConfig};
    use solana_rpc_client::rpc_sender::{RpcSender, RpcTransportStats};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    const NEP_WALLET: Pubkey = Pubkey::new_from_array([0x11; 32]);
    const NEP_OWNER: Pubkey = Pubkey::new_from_array([0x22; 32]);
    const NEP_DATA: [u8; 6] = [1, 2, 3, 4, 5, 6];
    const NEP_LAMPORTS: u64 = 1_234_567;

    fn antwoord(value: Value) -> Value {
        json!({ "context": { "slot": 1 }, "value": value })
    }

    fn geldig_account(data: Value, owner: &str) -> Value {
        json!({
            "lamports": NEP_LAMPORTS,
            "data": data,
            "owner": owner,
            "executable": false,
            "rentEpoch": 0,
            "space": NEP_DATA.len(),
        })
    }

    fn nepclient(get_account_info: Value) -> RpcClient {
        let mut mocks = Mocks::new();
        mocks.insert(RpcRequest::GetAccountInfo, get_account_info);
        RpcClient::new_mock_with_mocks("succeeds".to_string(), mocks)
    }

    fn rpc_fouttekst(resultaat: Result<Account, ExecuteError>) -> String {
        match resultaat {
            Err(ExecuteError::RpcError(tekst)) => tekst,
            Err(andere) => panic!("verwacht RpcError, kreeg {andere:?}"),
            Ok(account) => panic!("verwacht een fout, kreeg een account met {} lamports", account.lamports),
        }
    }

    // (a) Ongeldige base64 in het data-veld, rest geldig.
    #[test]
    fn lees_account_ongeldige_base64_geeft_rpc_error() {
        let rpc = nepclient(antwoord(geldig_account(
            json!(["!!! geen base64 !!!", "base64"]),
            &NEP_OWNER.to_string(),
        )));
        let tekst = rpc_fouttekst(lees_account(&rpc, &NEP_WALLET));
        assert!(tekst.starts_with(&format!("AccountNotFound: pubkey={NEP_WALLET}")), "{tekst}");
    }

    // (a2) Geldige data, maar een owner die geen pubkey is.
    #[test]
    fn lees_account_ongeldige_owner_geeft_rpc_error() {
        let rpc = nepclient(antwoord(geldig_account(
            json!([base64::engine::general_purpose::STANDARD.encode(NEP_DATA), "base64"]),
            "geen-geldige-owner",
        )));
        let tekst = rpc_fouttekst(lees_account(&rpc, &NEP_WALLET));
        assert!(tekst.starts_with(&format!("AccountNotFound: pubkey={NEP_WALLET}")), "{tekst}");
    }

    // (a3) Een ander dataformaat dan binair (jsonParsed).
    #[test]
    fn lees_account_json_dataformaat_geeft_rpc_error() {
        let rpc = nepclient(antwoord(geldig_account(
            json!({ "program": "nep", "parsed": { "x": 1 }, "space": 6 }),
            &NEP_OWNER.to_string(),
        )));
        let tekst = rpc_fouttekst(lees_account(&rpc, &NEP_WALLET));
        assert!(tekst.starts_with(&format!("AccountNotFound: pubkey={NEP_WALLET}")), "{tekst}");
    }

    // (b) value null: het account bestaat niet. Zelfde tekst als in 2.3.13
    // (get_account: "AccountNotFound: pubkey=...").
    #[test]
    fn lees_account_value_null_geeft_account_not_found() {
        let rpc = nepclient(antwoord(Value::Null));
        let tekst = rpc_fouttekst(lees_account(&rpc, &NEP_WALLET));
        assert_eq!(tekst, format!("AccountNotFound: pubkey={NEP_WALLET}"));
    }

    // (c) Geldig account: data, lamports en owner komen ongewijzigd terug.
    #[test]
    fn lees_account_geldig_account_geeft_data_lamports_owner() {
        use base64::engine::general_purpose::STANDARD;
        let rpc = nepclient(antwoord(geldig_account(
            json!([STANDARD.encode(NEP_DATA), "base64"]),
            &NEP_OWNER.to_string(),
        )));
        let account = lees_account(&rpc, &NEP_WALLET).unwrap_or_else(|e| panic!("verwacht Ok, kreeg {e:?}"));
        assert_eq!(account.data, NEP_DATA.to_vec());
        assert_eq!(account.lamports, NEP_LAMPORTS);
        assert_eq!(account.owner, NEP_OWNER);
        assert!(!account.executable);
    }

    // (d) lees_account vraagt precies hetzelfde verzoek (methode en parameters,
    // dus ook encoding en commitment) als get_account_with_commitment met de
    // commitment van de client. Een eigen nep-RpcSender legt de verzoeken vast.
    #[derive(Clone, Default)]
    struct Opnemer(Arc<Mutex<Vec<(String, Value)>>>);

    impl RpcSender for Opnemer {
        fn send<'a, 'b>(
            &'a self,
            request: RpcRequest,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = ClientResult<Value>> + Send + 'b>>
        where
            'a: 'b,
            Self: 'b,
        {
            self.0.lock().unwrap().push((request.to_string(), params));
            Box::pin(async { Ok(antwoord(Value::Null)) })
        }
        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }
        fn url(&self) -> String {
            "opnemer".to_string()
        }
    }

    #[test]
    fn lees_account_vraagt_zelfde_verzoek_als_get_account_with_commitment() {
        let referentie = Opnemer::default();
        let rpc = RpcClient::new_sender(referentie.clone(), RpcClientConfig::default());
        let _ = rpc.get_account_with_commitment(&NEP_WALLET, rpc.commitment());

        let nieuw = Opnemer::default();
        let rpc = RpcClient::new_sender(nieuw.clone(), RpcClientConfig::default());
        let _ = lees_account(&rpc, &NEP_WALLET);

        let referentie = referentie.0.lock().unwrap().clone();
        let nieuw = nieuw.0.lock().unwrap().clone();
        assert_eq!(referentie.len(), 1);
        assert_eq!(nieuw, referentie);
        assert_eq!(referentie[0].0, "getAccountInfo");
        assert_eq!(referentie[0].1[1]["encoding"], "base64+zstd");
    }

    // §206: verstuur_en_bevestig met een nepserver (eigen RpcSender, geen
    // netwerk). Het script krijgt de methode en het hoeveelste verzoek met die
    // methode (vanaf 0); alle verzoeken worden vastgelegd.
    use solana_rpc_client::api::request::{RpcError, RpcResponseErrorData};

    type Script = dyn Fn(&str, usize) -> ClientResult<Value> + Send + Sync;

    #[derive(Clone)]
    struct NepServer {
        script: Arc<Script>,
        verzoeken: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl RpcSender for NepServer {
        fn send<'a, 'b>(
            &'a self,
            request: RpcRequest,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = ClientResult<Value>> + Send + 'b>>
        where
            'a: 'b,
            Self: 'b,
        {
            let methode = request.to_string();
            let mut verzoeken = self.verzoeken.lock().unwrap();
            let n = verzoeken.iter().filter(|(m, _)| *m == methode).count();
            verzoeken.push((methode.clone(), params));
            drop(verzoeken);
            let antwoord = (self.script)(&methode, n);
            Box::pin(async move { antwoord })
        }
        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }
        fn url(&self) -> String {
            "nepserver".to_string()
        }
    }

    const TESTTIJDEN: Bevestigtijden =
        Bevestigtijden { interval: Duration::from_millis(1), tijdsgrens: Duration::from_millis(200) };

    fn nep_transactie(handtekening: [u8; 64]) -> Transaction {
        let ix = Instruction { program_id: SPANKWALLET_PROGRAM_ID, accounts: vec![], data: vec![1] };
        let message = Message::new_with_blockhash(&[ix], Some(&NEP_OWNER), &Hash::new_from_array([0x44; 32]));
        let mut tx = Transaction::new_unsigned(message);
        tx.signatures = vec![Signature::from(handtekening)];
        tx
    }

    const EIGEN: [u8; 64] = [0x55; 64];

    struct Uitslag {
        resultaat: Result<Signature, ExecuteError>,
        verzoeken: Vec<(String, Value)>,
        duur: Duration,
    }

    impl Uitslag {
        fn aantal(&self, methode: &str) -> usize {
            self.verzoeken.iter().filter(|(m, _)| m == methode).count()
        }
        fn onbekend(&self) -> &str {
            match &self.resultaat {
                Err(ExecuteError::BevestigingOnbekend(tekst)) => tekst,
                andere => panic!("verwacht BevestigingOnbekend, kreeg {andere:?}"),
            }
        }
    }

    // Draait verstuur_en_bevestig in een eigen thread, van buitenaf begrensd op
    // 10 seconden: een lus zonder tijdsgrens maakt de test rood in plaats van
    // de testrun te laten hangen.
    fn draai_tijden(
        tx: Transaction,
        tijden: Bevestigtijden,
        script: impl Fn(&str, usize) -> ClientResult<Value> + Send + Sync + 'static,
    ) -> Uitslag {
        let server = NepServer { script: Arc::new(script), verzoeken: Arc::default() };
        let verzoeken = server.verzoeken.clone();
        let (zender, ontvanger) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rpc = RpcClient::new_sender(server, RpcClientConfig::default());
            let start = Instant::now();
            let resultaat = verstuur_en_bevestig(&rpc, &tx, tijden);
            let _ = zender.send((resultaat, start.elapsed()));
        });
        let (resultaat, duur) = ontvanger
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("verstuur_en_bevestig eindigt niet binnen 10 seconden"));
        let verzoeken = verzoeken.lock().unwrap().clone();
        Uitslag { resultaat, verzoeken, duur }
    }

    fn draai_met(tx: Transaction, script: impl Fn(&str, usize) -> ClientResult<Value> + Send + Sync + 'static) -> Uitslag {
        draai_tijden(tx, TESTTIJDEN, script)
    }

    fn draai(script: impl Fn(&str, usize) -> ClientResult<Value> + Send + Sync + 'static) -> Uitslag {
        draai_met(nep_transactie(EIGEN), script)
    }

    fn eigen_tekst() -> String {
        Signature::from(EIGEN).to_string()
    }

    fn lijst(value: Value) -> ClientResult<Value> {
        Ok(antwoord(value))
    }

    fn status(niveau: &str, fout: Option<Value>) -> Value {
        let confirmations = if niveau == "finalized" { Value::Null } else { json!(3) };
        let legacy = match &fout {
            None => json!({ "Ok": null }),
            Some(f) => json!({ "Err": f }),
        };
        json!({
            "slot": 7,
            "confirmations": confirmations,
            "status": legacy,
            "err": fout,
            "confirmationStatus": niveau,
        })
    }

    fn instructiefout() -> Value {
        json!({ "InstructionError": [1, { "Custom": 6001 }] })
    }

    fn transportfout() -> ClientResult<Value> {
        Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "nep: time-out").into())
    }

    fn rpc_fout(code: i64, data: RpcResponseErrorData) -> ClientResult<Value> {
        Err(RpcError::RpcResponseError { code, message: format!("nep: fout {code}"), data }.into())
    }

    fn preflight(err: Value) -> RpcResponseErrorData {
        let resultaat = serde_json::from_value(json!({ "err": err, "logs": ["nep-log"] }))
            .unwrap_or_else(|e| panic!("nep-preflightresultaat: {e}"));
        RpcResponseErrorData::SendTransactionPreflightFailure(resultaat)
    }

    fn verstuurd_ok(methode: &str) -> Option<ClientResult<Value>> {
        (methode == "sendTransaction").then(|| Ok(json!(eigen_tekst())))
    }

    fn onverwacht(methode: &str) -> ClientResult<Value> {
        panic!("onverwacht verzoek {methode}")
    }

    // a. Bevestigd op finalized (de commitment van de client), zonder fout.
    #[test]
    fn bevestig_a_finalized_zonder_fout_geeft_eigen_tekst() {
        let u = draai(|m, _| {
            verstuurd_ok(m)
                
                .unwrap_or_else(|| match m {
                    "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
                    _ => onverwacht(m),
                })
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        // Dezelfde vaste nephandtekening als in tests/unit/executeFout.ts.
        assert_eq!(
            eigen_tekst(),
            "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU"
        );
        assert_eq!(u.aantal("sendTransaction"), 1);
        // Gevraagd wordt naar de eigen handtekening.
        assert_eq!(u.verzoeken[1].0, "getSignatureStatuses");
        assert_eq!(u.verzoeken[1].1, json!([[eigen_tekst()]]));
        // De preflight gebruikt de commitment van de client.
        assert_eq!(u.verzoeken[0].1[1]["preflightCommitment"], "finalized");
    }

    // b. Transactiefout op finalized: mislukt, met de volledige handtekening.
    #[test]
    fn bevestig_b_transactiefout_op_finalized_geeft_mislukt_met_handtekening() {
        let u = draai(|m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!([status("finalized", Some(instructiefout()))])),
                _ => onverwacht(m),
            })
        });
        match &u.resultaat {
            Err(ExecuteError::TransactieMislukt(tekst)) => {
                assert!(tekst.contains(&eigen_tekst()), "{tekst}");
                assert!(tekst.contains("custom program error: 0x1771"), "{tekst}");
            }
            andere => panic!("verwacht TransactieMislukt, kreeg {andere:?}"),
        }
        assert_eq!(u.aantal("sendTransaction"), 1);
    }

    // c. Preflight weigert met een transactiefout: niet verstuurd, gewone fout,
    // geen statusopvraag.
    #[test]
    fn bevestig_c_preflight_weigering_geeft_rpc_error_zonder_pollen() {
        let u = draai(|m, _| match m {
            "sendTransaction" => rpc_fout(-32002, preflight(instructiefout())),
            _ => onverwacht(m),
        });
        match &u.resultaat {
            Err(ExecuteError::RpcError(tekst)) => assert!(tekst.contains("-32002"), "{tekst}"),
            andere => panic!("verwacht RpcError, kreeg {andere:?}"),
        }
        assert_eq!(u.aantal("sendTransaction"), 1);
        assert_eq!(u.verzoeken.len(), 1);
    }

    // c. Ook een weigering vóór doorsturen zonder preflightdata (handtekening
    // klopt niet, -32003).
    #[test]
    fn bevestig_c_handtekeningweigering_geeft_rpc_error() {
        let u = draai(|m, _| match m {
            "sendTransaction" => rpc_fout(-32003, RpcResponseErrorData::Empty),
            _ => onverwacht(m),
        });
        assert!(matches!(u.resultaat, Err(ExecuteError::RpcError(_))), "{:?}", u.resultaat);
        assert_eq!(u.verzoeken.len(), 1);
    }

    // De volledige lijst weigercodes, en codes die er bewust niet in staan.
    #[test]
    fn bevestig_weigercodes_precies_deze_lijst() {
        let weigering = [-32003, -32006, -32013, -32015, -32016, -32602];
        for code in (-32050..=-32000).chain(-32700..=-32600).chain([-1, 0, 1, 429]) {
            if code == -32002 {
                continue; // eigen tests hierboven en hieronder
            }
            let fout = rpc_fout(code, RpcResponseErrorData::Empty).unwrap_err();
            let geweigerd = matches!(beoordeel_verzendfout(&fout), Verzendfout::Geweigerd(_));
            assert_eq!(geweigerd, weigering.contains(&code), "code {code}");
        }
    }

    // BlockhashNotFound en -32005 zeggen iets over de node, niet over de
    // transactie: altijd pollen. Met status: succes; zonder: onbekend.
    #[test]
    fn bevestig_blockhash_not_found_en_node_niet_gezond_gaan_pollen() {
        let fouten: [fn() -> ClientResult<Value>; 3] = [
            || rpc_fout(-32002, preflight(json!("BlockhashNotFound"))),
            || rpc_fout(-32005, RpcResponseErrorData::Empty),
            || rpc_fout(-32005, RpcResponseErrorData::NodeUnhealthy { num_slots_behind: Some(9) }),
        ];
        for fout in fouten {
            for landt in [true, false] {
                let u = draai(move |m, _| match m {
                    "sendTransaction" => fout(),
                    "getSignatureStatuses" if landt => lijst(json!([status("finalized", None)])),
                    "getSignatureStatuses" => lijst(json!([null])),
                    _ => onverwacht(m),
                });
                if landt {
                    assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
                } else {
                    assert!(u.onbekend().contains(&eigen_tekst()));
                }
                assert_eq!(u.aantal("sendTransaction"), 1);
            }
        }
    }

    // AlreadyProcessed is geen weigering: pollen.
    #[test]
    fn bevestig_already_processed_gaat_pollen() {
        let u = draai(|m, _| match m {
            "sendTransaction" => rpc_fout(-32002, preflight(json!("AlreadyProcessed"))),
            "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
            _ => onverwacht(m),
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        assert_eq!(u.aantal("sendTransaction"), 1);
    }

    // AlreadyProcessed zonder status binnen de tijd: onbekend, niet "mislukt".
    #[test]
    fn bevestig_already_processed_zonder_status_is_onbekend() {
        let u = draai(|m, _| match m {
            "sendTransaction" => rpc_fout(-32002, preflight(json!("AlreadyProcessed"))),
            "getSignatureStatuses" => lijst(json!([null])),
            _ => onverwacht(m),
        });
        assert!(u.onbekend().contains("bij versturen: de server meldde AlreadyProcessed"), "{}", u.onbekend());
        assert!(u.onbekend().contains(&eigen_tekst()));
    }

    // Preflightfout zonder leesbare data, of een code die niet vóór doorsturen
    // hoort (-32603): onbekend of de server hem doorstuurde, dus pollen.
    #[test]
    fn bevestig_onduidelijke_jsonrpc_fout_bij_versturen_gaat_pollen() {
        for (code, data) in [(-32002, RpcResponseErrorData::Empty), (-32603, RpcResponseErrorData::Empty)] {
            let fout = std::sync::Mutex::new(Some(rpc_fout(code, data)));
            let u = draai(move |m, _| match m {
                "sendTransaction" => fout.lock().unwrap().take().unwrap_or_else(|| onverwacht(m)),
                "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
                _ => onverwacht(m),
            });
            assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()), "code {code}");
        }
    }

    // Transportfout bij versturen, daarna wel een status: succes.
    #[test]
    fn bevestig_transportfout_bij_versturen_daarna_status_is_succes() {
        let u = draai(|m, n| match m {
            "sendTransaction" => transportfout(),
            "getSignatureStatuses" if n < 3 => lijst(json!([null])),
            "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
            _ => onverwacht(m),
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        assert_eq!(u.aantal("sendTransaction"), 1);
        assert_eq!(u.aantal("getSignatureStatuses"), 4);
    }

    // Transportfout bij versturen, nooit een status: onbekend na de tijdsgrens.
    #[test]
    fn bevestig_transportfout_bij_versturen_zonder_status_is_onbekend() {
        let u = draai(|m, _| match m {
            "sendTransaction" => transportfout(),
            "getSignatureStatuses" => lijst(json!([null])),
            _ => onverwacht(m),
        });
        let tekst = u.onbekend();
        assert!(tekst.contains(&eigen_tekst()), "{tekst}");
        assert!(tekst.contains("geen bevestiging op Finalized binnen 200ms"), "{tekst}");
        assert_eq!(u.aantal("sendTransaction"), 1);
        assert!(u.duur >= TESTTIJDEN.tijdsgrens);
    }

    // Lege lijst en te lange lijst: geen paniek, geen succes; onbekend.
    #[test]
    fn bevestig_lege_of_te_lange_statuslijst_is_onbekend() {
        for (waarde, aantal) in [(json!([]), 0), (json!([null, null]), 2)] {
            let u = draai(move |m, _| {
                verstuurd_ok(m).unwrap_or_else(|| match m {
                    "getSignatureStatuses" => lijst(waarde.clone()),
                    _ => onverwacht(m),
                })
            });
            let tekst = u.onbekend();
            assert!(tekst.contains(&format!("statuslijst met {aantal} elementen")), "{tekst}");
        }
        // Twee elementen waarvan het eerste bevestigd is: geen succes.
        let u = draai(|m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!([status("finalized", None), null])),
                _ => onverwacht(m),
            })
        });
        u.onbekend();
    }

    // Onleesbaar statusantwoord (geen lijst): fout per ronde, uiteindelijk onbekend.
    #[test]
    fn bevestig_onleesbaar_statusantwoord_is_onbekend() {
        let u = draai(|m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!({ "geen": "lijst" })),
                _ => onverwacht(m),
            })
        });
        assert!(u.onbekend().contains("statusopvraag mislukt"), "{}", u.onbekend());
    }

    // Altijd null: eindigt op de tijdsgrens, onbekend.
    #[test]
    fn bevestig_status_altijd_null_eindigt_op_tijdsgrens() {
        let u = draai(|m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!([null])),
                _ => onverwacht(m),
            })
        });
        assert!(u.onbekend().contains("nog geen status"), "{}", u.onbekend());
        assert!(u.duur >= TESTTIJDEN.tijdsgrens);
        assert!(u.duur < Duration::from_secs(5), "{:?}", u.duur);
        assert!(u.aantal("getSignatureStatuses") > 1);
    }

    // Op de tijdsgrens volgt nog een laatste opvraag; die telt volledig mee. Het
    // interval is langer dan de tijdsgrens, dus er zijn precies twee opvragen.
    const TWEE_OPVRAGEN: Bevestigtijden =
        Bevestigtijden { interval: Duration::from_secs(30), tijdsgrens: Duration::from_millis(100) };

    #[test]
    fn bevestig_laatste_opvraag_transactiefout_is_mislukt() {
        let u = draai_tijden(nep_transactie(EIGEN), TWEE_OPVRAGEN, |m, n| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" if n == 0 => lijst(json!([null])),
                "getSignatureStatuses" => lijst(json!([status("finalized", Some(instructiefout()))])),
                _ => onverwacht(m),
            })
        });
        match &u.resultaat {
            Err(ExecuteError::TransactieMislukt(tekst)) => assert!(tekst.contains(&eigen_tekst()), "{tekst}"),
            andere => panic!("verwacht TransactieMislukt, kreeg {andere:?}"),
        }
        assert_eq!(u.aantal("getSignatureStatuses"), 2);
    }

    #[test]
    fn bevestig_laatste_opvraag_bevestigd_is_succes() {
        let u = draai_tijden(nep_transactie(EIGEN), TWEE_OPVRAGEN, |m, n| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" if n == 0 => lijst(json!([null])),
                "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
                _ => onverwacht(m),
            })
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        assert_eq!(u.aantal("getSignatureStatuses"), 2);
    }

    // Tussen twee opvragen zit het interval.
    #[test]
    fn bevestig_wacht_het_interval_tussen_opvragen() {
        let tijden = Bevestigtijden { interval: Duration::from_millis(100), tijdsgrens: Duration::from_millis(450) };
        let u = draai_tijden(nep_transactie(EIGEN), tijden, |m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!([null])),
                _ => onverwacht(m),
            })
        });
        u.onbekend();
        let n = u.aantal("getSignatureStatuses");
        assert!((2..=6).contains(&n), "{n} opvragen in {:?}", u.duur);
    }

    #[test]
    fn bevestig_standaardtijden() {
        assert_eq!(STANDAARD_BEVESTIGTIJDEN.interval, Duration::from_millis(500));
        assert_eq!(STANDAARD_BEVESTIGTIJDEN.tijdsgrens, Duration::from_secs(60));
    }

    // Brontest: execute_action verstuurt alleen via verstuur_en_bevestig.
    #[test]
    fn execute_action_verstuurt_alleen_via_verstuur_en_bevestig() {
        let bron = include_str!("execute.rs");
        let functie = |naam: &str| {
            let begin = bron.find(naam).unwrap();
            &bron[begin..begin + bron[begin..].find("\n}\n").unwrap()]
        };
        let (commando, uitvoering) = (functie("\npub fn execute_action("), functie("\npub(crate) fn voer_uit("));
        assert_eq!(commando.matches("voer_uit(&gegevensmap(&app)?, input, rpc_client, betaler, STANDAARD_BEVESTIGTIJDEN)").count(), 1);
        assert_eq!(uitvoering.matches("verstuur_en_bevestig(&rpc, &transaction, tijden)").count(), 1);
        for verboden in ["send_", "get_signature", "confirm_"] {
            assert!(!commando.contains(verboden) && !uitvoering.contains(verboden), "execute_action gebruikt {verboden}");
        }
        let productie = bron.split("#[cfg(test)]\nmod tests").next().unwrap();
        assert_eq!(productie.matches("send_transaction(").count(), 1);
    }

    // Een fout bij een statusopvraag breekt niet af; daarna herstelt de server.
    #[test]
    fn bevestig_statusfout_die_herstelt_is_succes() {
        let u = draai(|m, n| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" if n < 2 => transportfout(),
                "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
                _ => onverwacht(m),
            })
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        assert_eq!(u.aantal("getSignatureStatuses"), 3);
    }

    // Status onder finalized (confirmed, ook met transactiefout, of met een
    // tegenstrijdige confirmationStatus): geen succes en geen "mislukt".
    #[test]
    fn bevestig_status_onder_vereiste_commitment_is_onbekend() {
        let tegenstrijdig = {
            let mut s = status("finalized", None);
            s["confirmationStatus"] = json!("confirmed");
            s
        };
        for waarde in [
            status("confirmed", None),
            status("processed", None),
            status("confirmed", Some(instructiefout())),
            tegenstrijdig,
        ] {
            let u = draai(move |m, _| {
                verstuurd_ok(m).unwrap_or_else(|| match m {
                    "getSignatureStatuses" => lijst(json!([waarde.clone()])),
                    _ => onverwacht(m),
                })
            });
            assert!(u.onbekend().contains("laatst gezien"), "{}", u.onbekend());
        }
    }

    // confirmationStatus ontbreekt (oudere nodes): dan beslist `confirmations`
    // (null = finalized). Zegt confirmationStatus finalized maar confirmations
    // niet, dan is het nog niet bevestigd.
    #[test]
    fn bevestig_ontbrekende_confirmation_status() {
        let zonder = |niveau: &str| {
            let mut s = status(niveau, None);
            s.as_object_mut().unwrap().remove("confirmationStatus");
            s
        };
        let vraag = |waarde: Value| {
            draai(move |m, _| {
                verstuurd_ok(m).unwrap_or_else(|| match m {
                    "getSignatureStatuses" => lijst(json!([waarde.clone()])),
                    _ => onverwacht(m),
                })
            })
        };
        let u = vraag(zonder("finalized"));
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        assert!(vraag(zonder("confirmed")).onbekend().contains("laatst gezien"));
        let mut tegenstrijdig = status("confirmed", None);
        tegenstrijdig["confirmationStatus"] = json!("finalized");
        assert!(vraag(tegenstrijdig).onbekend().contains("laatst gezien"));
    }

    // Status en err die elkaar tegenspreken: geen succes.
    #[test]
    fn bevestig_tegenstrijdige_status_en_err_is_geen_succes() {
        let mut s = status("finalized", None);
        s["err"] = instructiefout();
        let u = draai(move |m, _| {
            verstuurd_ok(m).unwrap_or_else(|| match m {
                "getSignatureStatuses" => lijst(json!([s.clone()])),
                _ => onverwacht(m),
            })
        });
        assert!(u.onbekend().contains("spreken elkaar tegen"), "{}", u.onbekend());
    }

    // De server geeft een andere handtekening terug: die wordt genegeerd; de
    // eigen handtekening wordt gevolgd.
    #[test]
    fn bevestig_serverhandtekening_anders_volgt_eigen_tekst() {
        let andere = Signature::from([0x66; 64]).to_string();
        let u = draai(move |m, _| match m {
            "sendTransaction" => Ok(json!(andere)),
            "getSignatureStatuses" => lijst(json!([status("finalized", None)])),
            _ => onverwacht(m),
        });
        assert_eq!(u.resultaat.as_ref().map(|s| s.to_string()).ok(), Some(eigen_tekst()));
        let (_, params) = u.verzoeken.iter().find(|(m, _)| m == "getSignatureStatuses").unwrap();
        assert_eq!(params, &json!([[eigen_tekst()]]));
        assert_eq!(u.aantal("sendTransaction"), 1);
    }

    // Een niet-ondertekende transactie wordt niet verstuurd.
    #[test]
    fn bevestig_niet_ondertekend_verstuurt_niets() {
        let u = draai_met(nep_transactie([0; 64]), |m, _| onverwacht(m));
        assert!(matches!(u.resultaat, Err(ExecuteError::Internal(_))), "{:?}", u.resultaat);
        assert!(u.verzoeken.is_empty());
    }

    // De handtekening staat na serialisatie (de RPC-foutfilter) nog volledig
    // in de melding, ook als de reden een URL met sleutel bevat. Verschillende
    // handtekeningen, ook met nulbytes (base58 begint dan met '1').
    #[test]
    fn bevestig_handtekening_staat_na_serialisatie_volledig_in_melding() {
        let lek = ["https://devnet.helius-rpc.com/?api-key=", &"ab".repeat(4), "-", &"cd".repeat(2), "-", &"ef".repeat(2),
            "-", &"01".repeat(2), "-", &"23".repeat(6)]
            .concat();
        let mut bytes = [0u8; 64];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        let mut nullen = [0xffu8; 64];
        nullen[..3].fill(0);
        for h in [EIGEN, [0x01; 64], [0xff; 64], bytes, nullen] {
            let lek = lek.clone();
            let u = draai_met(nep_transactie(h), move |m, _| match m {
                "sendTransaction" => Err(std::io::Error::other(format!("error sending request for url ({lek})")).into()),
                "getSignatureStatuses" => lijst(json!([null])),
                _ => onverwacht(m),
            });
            let handtekening = Signature::from(h).to_string();
            let fout = u.resultaat.expect_err("verwacht BevestigingOnbekend");
            let json = serde_json::to_value(&fout).unwrap();
            assert_eq!(json["kind"], "BevestigingOnbekend");
            let melding = json["message"].as_str().unwrap();
            assert!(melding.lines().any(|regel| regel == handtekening), "{melding}");
            assert!(melding.contains("mogelijk al uitgevoerd"), "{melding}");
            assert!(melding.contains("bewaart deze handtekening, ook na herstarten"), "{melding}");
            assert!(melding.contains("Execute blijft uit tot de uitkomst vaststaat"), "{melding}");
            assert!(melding.contains("bij versturen: geen duidelijk antwoord"), "{melding}");
            assert!(melding.contains("helius-rpc.com/?[verborgen]"), "{melding}");
            assert!(!melding.contains(&"ab".repeat(4)), "sleutel in de melding: {melding}");
            assert!(format!("{fout:?}").contains(&handtekening));
        }
        // Ook TransactieMislukt houdt de handtekening heel.
        let fout = transactie_mislukt(&Signature::from(bytes), "Finalized", "nep");
        let json = serde_json::to_value(&fout).unwrap();
        assert_eq!(json["kind"], "TransactieMislukt");
        assert!(json["message"].as_str().unwrap().lines().any(|r| r == Signature::from(bytes).to_string()));
    }

    // Hieronder: verstuur_en_bevestig met het echte transport (rpc_sender.rs)
    // tegen een server op 127.0.0.1.
    use crate::rpc_sender::{client_voor_url, loopback};

    fn draai_http(verstuur: String, status: String) -> (Result<Signature, ExecuteError>, Vec<String>) {
        let server = loopback::start(move |m, _, s| {
            s.antwoord(if m == "sendTransaction" { &verstuur } else { &status });
        });
        let rpc = client_voor_url(server.url.clone()).unwrap();
        // Zoals draai_tijden: een paniek of een lus zonder einde wordt een fout.
        let (zender, ontvanger) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = zender.send(verstuur_en_bevestig(&rpc, &nep_transactie(EIGEN), TESTTIJDEN));
        });
        let uitslag = ontvanger
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|e| Err(ExecuteError::Internal(format!("paniek of geen einde: {e}"))));
        (uitslag, server.verzoeken())
    }

    fn http_result(result: Value) -> String {
        loopback::ok(&json!({ "jsonrpc": "2.0", "id": loopback::ID, "result": result }).to_string())
    }

    fn http_fout(fout: Value) -> String {
        loopback::ok(&json!({ "jsonrpc": "2.0", "id": loopback::ID, "error": fout }).to_string())
    }

    fn keer_verstuurd(verzoeken: &[String]) -> usize {
        verzoeken.iter().filter(|m| *m == "sendTransaction").count()
    }

    #[test]
    fn http_vreemd_antwoord_bij_versturen_gaat_pollen_met_een_verzending() {
        let mut mis = Vec::new();
        for (naam, vreemd) in loopback::vreemde_antwoorden() {
            let (r, v) = draai_http(vreemd, http_result(antwoord(json!([status("finalized", None)]))));
            if r.as_ref().map(|s| s.to_string()).ok() != Some(eigen_tekst()) || v != ["sendTransaction", "getSignatureStatuses"] {
                mis.push(format!("{naam}: {r:?} {v:?}"));
            }
        }
        assert!(mis.is_empty(), "{}", mis.join("\n"));
    }

    #[test]
    fn http_vreemd_antwoord_bij_status_is_onbekend() {
        let mut mis = Vec::new();
        for (naam, vreemd) in loopback::vreemde_antwoorden() {
            let (r, v) = draai_http(http_result(json!(eigen_tekst())), vreemd);
            if !matches!(r, Err(ExecuteError::BevestigingOnbekend(_))) || keer_verstuurd(&v) != 1 {
                mis.push(format!("{naam}: {r:?} {v:?}"));
            }
        }
        assert!(mis.is_empty(), "{}", mis.join("\n"));
    }

    // De echte JSON-RPC-foutvorm van Agave, door het transport heen.
    #[test]
    fn http_jsonrpc_fout_bij_versturen_wordt_goed_beoordeeld() {
        let preflight = |err: Value| {
            http_fout(json!({ "code": -32002, "message": "Transaction simulation failed", "data": { "err": err, "logs": ["nep-log"] } }))
        };
        let bevestigd = || http_result(antwoord(json!([status("finalized", None)])));
        for geweigerd in [preflight(instructiefout()), http_fout(json!({ "code": -32602, "message": "nep" }))] {
            let (r, v) = draai_http(geweigerd, bevestigd());
            assert!(matches!(r, Err(ExecuteError::RpcError(_))), "{r:?}");
            assert_eq!(v, ["sendTransaction"]);
        }
        for onbekend in [
            preflight(json!("BlockhashNotFound")),
            preflight(json!("AlreadyProcessed")),
            http_fout(json!({ "code": -32002, "message": "nep" })),
            http_fout(json!({ "code": -32005, "message": "Node is behind by 9 slots", "data": { "numSlotsBehind": 9 } })),
            http_fout(json!({ "code": -32603, "message": "nep" })),
        ] {
            let (r, v) = draai_http(onbekend, bevestigd());
            assert!(r.is_ok(), "{r:?}");
            assert_eq!(v, ["sendTransaction", "getSignatureStatuses"]);
        }
    }

    // §208. Test A: referentievector uit het draaien van de browser-client
    // (buildExecuteTransaction in client/src/execute.ts).
    const BROWSERVECTOR: &str = include_str!("../testdata/execute_browser_client.json");
    // Test B: de bron van het programma zelf.
    const PROGRAMMABRON: &str = include_str!("../../../programs/spankwallet/src/instructions.rs");

    // Programma, accounts (adres, ondertekenaar, schrijfbaar) en data.
    type Ontleed = (Pubkey, Vec<(Pubkey, bool, bool)>, Vec<u8>);

    fn sleutel(v: &Value) -> Pubkey {
        Pubkey::from_str(v.as_str().unwrap()).unwrap()
    }

    fn uit_hex(v: &Value) -> Vec<u8> {
        let tekst = v.as_str().unwrap();
        (0..tekst.len()).step_by(2).map(|i| u8::from_str_radix(&tekst[i..i + 2], 16).unwrap()).collect()
    }

    fn getal(v: &Value) -> u64 {
        v.as_str().unwrap().parse().unwrap()
    }

    fn metas(ix: &Instruction) -> Vec<(Pubkey, bool, bool)> {
        ix.accounts.iter().map(|m| (m.pubkey, m.is_signer, m.is_writable)).collect()
    }

    // Leest een legacy-bericht zoals het op de draad gaat.
    fn ontleed_bericht(bericht: &[u8]) -> Vec<Ontleed> {
        fn neem<'a>(rest: &mut &'a [u8], n: usize) -> &'a [u8] {
            let (kop, staart) = rest.split_at(n);
            *rest = staart;
            kop
        }
        fn lengte(rest: &mut &[u8]) -> usize {
            let (mut waarde, mut schuif) = (0, 0);
            loop {
                let b = neem(rest, 1)[0] as usize;
                waarde |= (b & 0x7f) << schuif;
                if b & 0x80 == 0 {
                    return waarde;
                }
                schuif += 7;
            }
        }
        let mut rest = bericht;
        let kop: Vec<usize> = neem(&mut rest, 3).iter().map(|b| *b as usize).collect();
        let aantal = lengte(&mut rest);
        let sleutels: Vec<Pubkey> = (0..aantal).map(|_| Pubkey::try_from(neem(&mut rest, 32)).unwrap()).collect();
        neem(&mut rest, 32); // blockhash
        let account = |i: usize| {
            let ondertekenaar = i < kop[0];
            let schrijfbaar = if ondertekenaar { i < kop[0] - kop[1] } else { i < aantal - kop[2] };
            (sleutels[i], ondertekenaar, schrijfbaar)
        };
        let instructies = (0..lengte(&mut rest))
            .map(|_| {
                let programma = sleutels[neem(&mut rest, 1)[0] as usize];
                let n = lengte(&mut rest);
                let accounts = neem(&mut rest, n).iter().map(|i| account(*i as usize)).collect();
                let n = lengte(&mut rest);
                (programma, accounts, neem(&mut rest, n).to_vec())
            })
            .collect();
        assert!(rest.is_empty());
        instructies
    }

    // Handtekening, publieke sleutel en bericht, via de offsets gelezen zoals de
    // precompile en het programma dat doen. De twee clients zetten sleutel en
    // handtekening in een andere volgorde; dat mag.
    fn secp_inhoud(data: &[u8]) -> [Vec<u8>; 3] {
        let u16_op = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as usize;
        assert_eq!(data[..2], [1, 0]);
        for index in [4, 8, 14] {
            assert_eq!(u16_op(index), 0xffff, "gegevens horen in dezelfde instructie te staan");
        }
        let deel = |begin: usize, n: usize| data[begin..begin + n].to_vec();
        [deel(u16_op(2), 64), deel(u16_op(6), 33), deel(u16_op(10), u16_op(12))]
    }

    #[test]
    fn execute_instructie_gelijk_aan_browser_client() {
        let vector: Value = serde_json::from_str(BROWSERVECTOR).unwrap();
        let (invoer, verwacht) = (&vector["invoer"], &vector["instructies"][1]);
        let client_data_json = URL_SAFE_NO_PAD.decode(invoer["client_data_json_b64url"].as_str().unwrap()).unwrap();
        let ix = build_execute_instruction(
            &sleutel(&invoer["wallet"]),
            &sleutel(&invoer["ontvanger"]),
            getal(&invoer["bedrag"]),
            getal(&invoer["nonce"]),
            &client_data_json,
        );
        let accounts: Vec<_> = verwacht["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (sleutel(&a["adres"]), a["ondertekenaar"].as_bool().unwrap(), a["schrijfbaar"].as_bool().unwrap()))
            .collect();
        assert_eq!(accounts.len(), 6);
        assert_eq!(ix.program_id, sleutel(&verwacht["programma"]));
        assert_eq!(metas(&ix), accounts);
        assert_eq!(ix.data, uit_hex(&verwacht["data_hex"]));
    }

    // Het hele pad: het bericht dat voer_uit laat ondertekenen, tegenover het
    // bericht van de browser-client bij dezelfde invoer. Er wordt niets verstuurd:
    // de nep-fee-payer weigert nadat het bericht is vastgelegd.
    #[test]
    fn execute_bericht_van_voer_uit_gelijk_aan_browser_client() {
        let vector: Value = serde_json::from_str(BROWSERVECTOR).unwrap();
        let invoer = &vector["invoer"];
        let tekst = |naam: &str| invoer[naam].as_str().unwrap().to_string();
        let map = tempfile::tempdir().unwrap();
        std::fs::File::create(map.path().join("openstaande-transactie.lock")).unwrap();
        let server = loopback::start(|methode, _, s| {
            let waarde = match methode {
                "getBalance" => json!(1_000_000),
                "getLatestBlockhash" => {
                    json!({ "blockhash": Pubkey::new_from_array([0x44; 32]).to_string(), "lastValidBlockHeight": 1 })
                }
                _ => return s.antwoord(&http_fout(json!({ "code": -32601, "message": "nep" }))),
            };
            s.antwoord(&http_result(json!({ "context": { "slot": 1 }, "value": waarde })));
        });
        let gezien = Mutex::new(None);
        let betaler = Betaler {
            adres: &|| Ok(tekst("betaler")),
            onderteken: &|bericht| {
                *gezien.lock().unwrap() = Some(bericht);
                Err(FeePayerError::NotSetUp)
            },
        };
        let input = ExecuteActionInput {
            wallet_pda: tekst("wallet"),
            recipient: tekst("ontvanger"),
            amount_lamports: getal(&invoer["bedrag"]),
            action_nonce: getal(&invoer["nonce"]),
            client_data_json_b64url: tekst("client_data_json_b64url"),
            authenticator_data_b64url: tekst("authenticator_data_b64url"),
            signature_der_b64url: tekst("signature_der_b64url"),
            passkey_compressed_pubkey_b64url: tekst("passkey_b64url"),
        };
        let uitkomst = voer_uit(map.path(), input, || client_voor_url(server.url.clone()), betaler, TESTTIJDEN);
        assert!(matches!(uitkomst, Err(ExecuteError::FeePayerNotUnlocked)));
        assert_eq!(keer_verstuurd(&server.verzoeken()), 0);

        let bericht = gezien.into_inner().unwrap().expect("geen bericht aangeboden");
        let (desktop, browser) = (ontleed_bericht(&bericht), ontleed_bericht(&uit_hex(&vector["bericht_hex"])));
        assert_eq!((desktop.len(), browser.len()), (2, 2));
        // De secp256r1-instructie staat direct voor execute: het programma leest
        // de instructie met index huidige - 1.
        assert_eq!((desktop[0].0, &desktop[0].1), (browser[0].0, &browser[0].1));
        assert_eq!(secp_inhoud(&desktop[0].2), secp_inhoud(&browser[0].2));
        assert_eq!(desktop[1], browser[1]);
    }

    // De velden van een Accounts-struct: naam, type en attributen, zonder
    // commentaar.
    fn accounts_velden(bron: &str, struct_naam: &str) -> Vec<(String, String, String)> {
        let kop = format!("\npub struct {struct_naam}<'info> {{\n");
        assert_eq!(bron.matches(&kop).count(), 1, "struct {struct_naam} niet precies een keer gevonden");
        let lichaam = &bron[bron.find(&kop).unwrap() + kop.len()..];
        let lichaam = &lichaam[..lichaam.find("\n}\n").unwrap()];
        let (mut velden, mut attributen) = (Vec::new(), String::new());
        for regel in lichaam.lines().map(|r| r.split("//").next().unwrap().trim()) {
            match regel.strip_prefix("pub ").and_then(|r| r.split_once(": ")) {
                Some((naam, soort)) => {
                    velden.push((naam.to_string(), soort.trim_end_matches(',').to_string(), std::mem::take(&mut attributen)));
                }
                None => attributen.push_str(regel),
            }
        }
        assert!(attributen.is_empty(), "niet gelezen: {attributen}");
        velden
    }

    // Test B: volgorde, schrijfbaar, ondertekenaar en PDA-seeds uit struct
    // Execute. Een nieuw, verwijderd of verplaatst veld maakt deze test rood.
    #[test]
    fn execute_accounts_gelijk_aan_struct_in_programma() {
        let (wallet, ontvanger) = (Pubkey::new_from_array([0x11; 32]), Pubkey::new_from_array([0x22; 32]));
        let verwacht: Vec<_> = accounts_velden(PROGRAMMABRON, "Execute")
            .into_iter()
            .map(|(naam, soort, attributen)| {
                let adres = match naam.as_str() {
                    "wallet" => wallet,
                    "recipient" => ontvanger,
                    "instructions_sysvar" => {
                        assert!(attributen.contains("address = IX_SYSVAR_ID"), "{attributen}");
                        sysvar::instructions::ID
                    }
                    _ => {
                        let seed = attributen
                            .split_once("seeds = [b\"")
                            .and_then(|(_, r)| r.split_once("\", wallet.key().as_ref()]"))
                            .unwrap_or_else(|| panic!("onbekend veld {naam}: {attributen}"))
                            .0;
                        Pubkey::find_program_address(&[seed.as_bytes(), wallet.as_ref()], &SPANKWALLET_PROGRAM_ID).0
                    }
                };
                let schrijfbaar = attributen
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|woord| woord == "mut");
                (adres, soort.starts_with("Signer"), schrijfbaar)
            })
            .collect();
        assert_eq!(metas(&build_execute_instruction(&wallet, &ontvanger, 1, 2, b"{}")), verwacht);
    }
}
