// §206: eigen transport voor al het RPC-verkeer van de app, in plaats van
// HttpSender uit solana-rpc-client 3.1.14. Die stuurt een verzoek bij HTTP 429
// tot vijf keer opnieuw (ook sendTransaction: het antwoord op een herhaling
// zegt niets over het eerste verzoek), volgt doorverwijzingen, wacht tot 30 s
// per verzoek, heeft geen grens op het antwoord, en raakt in paniek bij een
// antwoord dat geen JSON-object is (`json["error"]`) en bij een 3xx die niet
// gevolgd wordt (`error_for_status().unwrap_err()`).
//
// Hier: één verzoek per aanroep, geen doorverwijzing, een tijdsgrens over het
// hele verzoek (verbinden tot en met de laatste byte), een grens op het
// uitgepakte antwoord, en elk antwoord dat geen JSON-object met `result` of
// `error` is, is een fout. §207: ook een antwoord met een ander id dan het
// verzoek, en een `error` die geen object is (serde leest `[-32602, "x"]`
// anders als code en bericht, en dat telt als weigering). Een JSON-RPC-fout wordt, zoals in HttpSender,
// RpcResponseError met code, bericht en (bij -32002 en -32005) de data.
use crate::rpc::redact_rpc_error_text;
use reqwest::{header::CONTENT_TYPE, redirect, retry, Client};
use serde_json::Value;
use solana_rpc_client::api::client_error::{Error as ClientError, ErrorKind as ClientErrorKind, Result as ClientResult};
use solana_rpc_client::api::custom_error::{
    NodeUnhealthyErrorData, JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY, JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE,
};
use solana_rpc_client::api::error_object::RpcErrorObject;
use solana_rpc_client::api::request::{RpcError, RpcRequest, RpcResponseErrorData};
use solana_rpc_client::http_sender::HttpSender;
use solana_rpc_client::rpc_client::{RpcClient, RpcClientConfig};
use solana_rpc_client::rpc_sender::{RpcSender, RpcTransportStats};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const VERZOEK_TIJDSGRENS: Duration = Duration::from_secs(10);
// Ruim boven wat de app opvraagt (saldo, blockhash, status, wallet-account).
const MAX_ANTWOORD_BYTES: usize = 1024 * 1024;

pub(crate) fn client_voor_url(url: String) -> Result<RpcClient, String> {
    client_met_grenzen(url, VERZOEK_TIJDSGRENS, MAX_ANTWOORD_BYTES)
}

fn client_met_grenzen(url: String, tijdsgrens: Duration, max_bytes: usize) -> Result<RpcClient, String> {
    let sender = EnkelSender::new(url, tijdsgrens, max_bytes)?;
    Ok(RpcClient::new_sender(sender, RpcClientConfig::default()))
}

struct EnkelSender {
    client: Client,
    url: String,
    tijdsgrens: Duration,
    max_bytes: usize,
    volgnummer: AtomicU64,
}

impl EnkelSender {
    fn new(url: String, tijdsgrens: Duration, max_bytes: usize) -> Result<Self, String> {
        let client = Client::builder()
            .default_headers(HttpSender::default_headers())
            .timeout(tijdsgrens)
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            // Elke aanroep een nieuwe verbinding: op een hergebruikte
            // verbinding die net gesloten is, probeert hyper het opnieuw, of
            // blijft onduidelijk of het verzoek aankwam.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| format!("RPC-client niet te maken: {}", e.without_url()))?;
        Ok(Self { client, url, tijdsgrens, max_bytes, volgnummer: AtomicU64::new(0) })
    }

    // De URL (met sleutel) gaat al bij de bron uit de fout; de tekstfilter in
    // rpc.rs blijft de laatste grens.
    fn transportfout(&self, fout: reqwest::Error) -> ClientError {
        let soort = if fout.is_timeout() { format!("time-out na {:?}", self.tijdsgrens) } else { "transportfout".to_string() };
        ClientErrorKind::Custom(format!("RPC-verzoek: {soort}: {}", fout.without_url())).into()
    }

    async fn verstuur(&self, request: RpcRequest, params: Value) -> ClientResult<Value> {
        let id = self.volgnummer.fetch_add(1, Ordering::Relaxed);
        let mut antwoord = self
            .client
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .body(request.build_request_json(id, params).to_string())
            .send()
            .await
            .map_err(|e| self.transportfout(e))?;
        if !antwoord.status().is_success() {
            return Err(ClientErrorKind::Custom(format!("RPC-antwoord met HTTP-status {}", antwoord.status())).into());
        }
        let mut lichaam = Vec::new();
        // chunk() geeft uitgepakte bytes, dus de grens geldt ook voor gzip.
        while let Some(stuk) = antwoord.chunk().await.map_err(|e| self.transportfout(e))? {
            if stuk.len() > self.max_bytes.saturating_sub(lichaam.len()) {
                return Err(ongeldig(&format!("te groot (meer dan {} bytes)", self.max_bytes)));
            }
            lichaam.extend_from_slice(&stuk);
        }
        lees_antwoord(&lichaam, id)
    }
}

impl RpcSender for EnkelSender {
    fn send<'a, 'b>(
        &'a self,
        request: RpcRequest,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = ClientResult<Value>> + Send + 'b>>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(self.verstuur(request, params))
    }

    // Wordt in de app nergens gelezen.
    fn get_transport_stats(&self) -> RpcTransportStats {
        RpcTransportStats::default()
    }

    fn url(&self) -> String {
        redact_rpc_error_text(&self.url)
    }
}

fn ongeldig(reden: &str) -> ClientError {
    RpcError::RpcRequestError(format!("ongeldig RPC-antwoord: {reden}")).into()
}

fn lees_antwoord(lichaam: &[u8], id: u64) -> ClientResult<Value> {
    let Value::Object(mut antwoord) = serde_json::from_slice(lichaam).map_err(|e| ongeldig(&format!("geen JSON: {e}")))? else {
        return Err(ongeldig("geen JSON-object"));
    };
    if antwoord.get("id") != Some(&Value::from(id)) {
        return Err(ongeldig("id hoort niet bij dit verzoek"));
    }
    let fout = antwoord.remove("error").filter(|f| !f.is_null());
    match (fout, antwoord.remove("result")) {
        (None, Some(result)) => Ok(result),
        (None, None) => Err(ongeldig("geen result en geen error")),
        (Some(fout), None | Some(Value::Null)) => Err(jsonrpc_fout(fout)),
        // Tegenstrijdig: niet als weigering lezen.
        (Some(_), Some(_)) => Err(ongeldig("zowel result als error")),
    }
}

fn jsonrpc_fout(fout: Value) -> ClientError {
    if !fout.is_object() {
        return ongeldig("error is geen object");
    }
    // Ook data alleen als object: serde leest een array anders als velden.
    let data = fout.get("data").filter(|d| d.is_object()).cloned().unwrap_or(Value::Null);
    let RpcErrorObject { code, message } = match serde_json::from_value(fout) {
        Ok(object) => object,
        Err(e) => return ongeldig(&format!("error-veld niet te lezen: {e}")),
    };
    let data = match code {
        JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE => {
            serde_json::from_value(data).map(RpcResponseErrorData::SendTransactionPreflightFailure).ok()
        }
        JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY => serde_json::from_value(data)
            .map(|NodeUnhealthyErrorData { num_slots_behind }| RpcResponseErrorData::NodeUnhealthy { num_slots_behind })
            .ok(),
        _ => None,
    };
    RpcError::RpcResponseError { code, message, data: data.unwrap_or(RpcResponseErrorData::Empty) }.into()
}

// Loopback-server voor tests, ook gebruikt door execute.rs. De handler krijgt
// de RPC-methode, het hoeveelste verzoek met die methode (vanaf 0) en de
// verbinding.
#[cfg(test)]
pub(crate) mod loopback {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    pub(crate) struct Server {
        pub url: String,
        verzoeken: Arc<Mutex<Vec<String>>>,
    }

    // Staat in een antwoord op de plek van het id; Verbinding::antwoord vult het
    // id van het verzoek in, even lang, zodat content-length klopt.
    pub(crate) const ID: &str = "@ID@";

    pub(crate) struct Verbinding {
        pub stroom: TcpStream,
        pub params: serde_json::Value,
        id: serde_json::Value,
    }

    impl Verbinding {
        pub fn antwoord(&mut self, tekst: &str) {
            let id = format!("{:<6}", self.id.to_string());
            let _ = self.stroom.write_all(tekst.replace(&format!("\"{ID}\""), &id).as_bytes());
        }
    }

    impl Server {
        pub fn verzoeken(&self) -> Vec<String> {
            self.verzoeken.lock().unwrap().clone()
        }
    }

    fn lees_verzoek(s: &mut TcpStream) -> (String, serde_json::Value, serde_json::Value) {
        let mut gelezen = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let n = s.read(&mut buffer).unwrap_or(0);
            gelezen.extend_from_slice(&buffer[..n]);
            if let Some(kop) = gelezen.windows(4).position(|w| w == b"\r\n\r\n") {
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&gelezen[kop + 4..]) {
                    return (json["method"].as_str().unwrap_or("?").to_string(), json["id"].clone(), json["params"].clone());
                }
            }
            if n == 0 {
                return ("?".to_string(), serde_json::Value::Null, serde_json::Value::Null);
            }
        }
    }

    pub(crate) fn start(handler: impl Fn(&str, usize, &mut Verbinding) + Send + Sync + 'static) -> Server {
        let luisteraar = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/?api-key=nepsleutel", luisteraar.local_addr().unwrap());
        let verzoeken = Arc::new(Mutex::new(Vec::<String>::new()));
        let (logboek, handler) = (verzoeken.clone(), Arc::new(handler));
        std::thread::spawn(move || {
            for verbinding in luisteraar.incoming() {
                let (mut s, logboek, handler) = (verbinding.unwrap(), logboek.clone(), handler.clone());
                std::thread::spawn(move || {
                    let (methode, id, params) = lees_verzoek(&mut s);
                    let n = {
                        let mut v = logboek.lock().unwrap();
                        let n = v.iter().filter(|m| **m == methode).count();
                        v.push(methode.clone());
                        n
                    };
                    handler(&methode, n, &mut Verbinding { stroom: s, params, id });
                });
            }
        });
        Server { url, verzoeken }
    }

    pub(crate) fn http(status: &str, extra: &str, lichaam: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{lichaam}",
            lichaam.len()
        )
    }

    pub(crate) fn ok(lichaam: &str) -> String {
        http("200 OK", "", lichaam)
    }

    // Server die op elk verzoek hetzelfde antwoordt.
    pub(crate) fn vast(antwoord: String) -> Server {
        start(move |_, _, s| s.antwoord(&antwoord))
    }

    // Antwoorden die geen JSON-RPC-antwoord zijn: altijd een fout, nooit paniek.
    pub(crate) fn vreemde_antwoorden() -> Vec<(&'static str, String)> {
        vec![
            ("lege array", ok("[]")),
            ("tekst", ok("\"ok\"")),
            ("getal", ok("1")),
            ("true", ok("true")),
            ("null", ok("null")),
            ("leeg object", ok("{}")),
            ("alleen id", ok(r#"{"id":"@ID@"}"#)),
            ("leeg lichaam", ok("")),
            ("geen JSON", ok("<html>")),
            ("batch", ok(r#"[{"jsonrpc":"2.0","id":"@ID@","result":1}]"#)),
            ("error als tekst", ok(r#"{"id":"@ID@","error":"x"}"#)),
            ("error zonder code", ok(r#"{"id":"@ID@","error":{"message":"x"}}"#)),
            ("error null zonder result", ok(r#"{"id":"@ID@","error":null}"#)),
            ("result en error", ok(r#"{"id":"@ID@","result":1,"error":{"code":-32602,"message":"x"}}"#)),
            ("error als array", ok(r#"{"id":"@ID@","error":[-32602,"x"]}"#)),
            ("weigering zonder id", ok(r#"{"error":{"code":-32602,"message":"x"}}"#)),
            ("weigering met id null", ok(r#"{"id":null,"error":{"code":-32602,"message":"x"}}"#)),
            ("weigering met ander id", ok(r#"{"id":999999,"error":{"code":-32602,"message":"x"}}"#)),
            ("300", http("300 Multiple Choices", "", "")),
            ("302 zonder Location", http("302 Found", "", "")),
            ("304", http("304 Not Modified", "", "")),
            ("429", http("429 Too Many Requests", "retry-after: 0\r\n", "")),
            ("500 met JSON-RPC-fout", http("500 Internal Server Error", "", r#"{"id":"@ID@","error":{"code":-32602,"message":"x"}}"#)),
            ("502", http("502 Bad Gateway", "", "")),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::loopback::{http, ok, start, vast, vreemde_antwoorden};
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use solana_sdk::{pubkey::Pubkey, signature::Signature};
    use std::io::{Read, Write};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::time::Instant;

    const NEP: Pubkey = Pubkey::new_from_array([0x11; 32]);

    fn client(url: &str) -> RpcClient {
        client_voor_url(url.to_string()).unwrap()
    }

    fn slotfout(rpc: &RpcClient) -> String {
        let fout = rpc.get_slot().expect_err("verwacht een fout");
        assert!(!format!("{fout} {fout:?}").contains("nepsleutel"), "URL-query in de fout: {fout:?}");
        fout.to_string()
    }

    #[test]
    fn sender_goed_antwoord_geeft_result() {
        let server = vast(ok(r#"{"jsonrpc":"2.0","id":"@ID@","result":42,"error":null}"#));
        assert_eq!(client(&server.url).get_slot().unwrap(), 42);
        assert_eq!(server.verzoeken(), ["getSlot"]);
    }

    // Elke RPC-methode die de app gebruikt (behalve versturen, zie execute.rs)
    // tegen elk vreemd antwoord: een fout, geen paniek, precies één verzoek.
    #[test]
    fn sender_vreemd_antwoord_is_fout_zonder_paniek_en_zonder_herhaling() {
        type Aanroep = fn(&RpcClient) -> bool;
        let methoden: [(&str, Aanroep); 6] = [
            // Ruw: de fout komt van het transport zelf, niet pas van het type.
            ("getHealth", |r| r.send::<Value>(RpcRequest::GetHealth, Value::Null).is_err()),
            ("getBalance", |r| r.get_balance(&NEP).is_err()),
            ("getLatestBlockhash", |r| r.get_latest_blockhash().is_err()),
            ("requestAirdrop", |r| r.request_airdrop(&NEP, 1).is_err()),
            ("getSignatureStatuses", |r| r.get_signature_statuses(&[Signature::from([0x55; 64])]).is_err()),
            ("getAccountInfo", |r| r.get_ui_account_with_config(&NEP, Default::default()).is_err()),
        ];
        let mut mis = Vec::new();
        for (naam, antwoord) in vreemde_antwoorden() {
            for (methode, aanroep) in methoden {
                let server = vast(antwoord.clone());
                let rpc = client(&server.url);
                match catch_unwind(AssertUnwindSafe(|| aanroep(&rpc))) {
                    Ok(true) => {}
                    Ok(false) => mis.push(format!("{naam}/{methode}: geen fout")),
                    Err(_) => mis.push(format!("{naam}/{methode}: paniek")),
                }
                let n = server.verzoeken().len();
                if n != 1 {
                    mis.push(format!("{naam}/{methode}: {n} verzoeken"));
                }
            }
        }
        assert!(mis.is_empty(), "{}", mis.join("\n"));
    }

    #[test]
    fn sender_429_geeft_een_verzoek() {
        let server = vast(http("429 Too Many Requests", "retry-after: 0\r\n", ""));
        let tekst = slotfout(&client(&server.url));
        assert!(tekst.contains("429"), "{tekst}");
        assert_eq!(server.verzoeken().len(), 1);
    }

    #[test]
    fn sender_volgt_geen_doorverwijzing() {
        for status in ["301 Moved Permanently", "302 Found", "303 See Other", "307 Temporary Redirect", "308 Permanent Redirect"] {
            let doel = vast(ok(r#"{"id":"@ID@","result":42}"#));
            let server = vast(http(status, &format!("location: {}\r\n", doel.url), ""));
            let tekst = slotfout(&client(&server.url));
            assert!(tekst.contains(&status[..3]), "{tekst}");
            assert!(doel.verzoeken().is_empty(), "{status} is gevolgd");
        }
    }

    #[test]
    fn sender_te_groot_antwoord_is_fout() {
        // Standaardgrens: precies 1 MiB mag, één byte meer niet.
        let vul = |n: usize| {
            let leeg = r#"{"id":"@ID@","result":7}"#;
            ok(&format!("{leeg}{}", " ".repeat(n - leeg.len())))
        };
        assert_eq!(client(&vast(vul(1024 * 1024)).url).get_slot().unwrap(), 7);
        let tekst = slotfout(&client(&vast(vul(1024 * 1024 + 1)).url));
        assert!(tekst.contains("te groot"), "{tekst}");
        // Lange stroom (64 MiB) zonder content-length: stopt op de grens.
        let server = start(|_, _, s| {
            let _ = s.stroom.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
            let _ = (0..1024).try_for_each(|_| s.stroom.write_all(&[b' '; 65536]));
        });
        let begin = Instant::now();
        let tekst = slotfout(&client(&server.url));
        assert!(tekst.contains("te groot"), "{tekst}");
        assert!(begin.elapsed() < Duration::from_secs(8));
    }

    // De grens telt uitgepakte bytes: 20 kB JSON in een gzip van nog geen 100 bytes.
    #[test]
    fn sender_grens_geldt_voor_uitgepakt_antwoord() {
        const GZ: &str = "H4sIAAAAAAACA+3BsQ2AIAAEwF2+trBmGxItSKxEK8LurEFxdyPtSjmPvHf/ny8lFQAAAAAAAAAAAAAAAAAAAAAAAIAtZC7p+IK1NE4AAA==";
        let start_gz = || {
            start(|_, _, s| {
                let gz = STANDARD.decode(GZ).unwrap();
                let kop = format!("HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", gz.len());
                let _ = s.stroom.write_all(&[kop.as_bytes(), &gz].concat());
            })
        };
        let vraag = |max: usize| {
            let server = start_gz();
            let rpc = client_met_grenzen(server.url.clone(), VERZOEK_TIJDSGRENS, max).unwrap();
            rpc.send::<String>(RpcRequest::GetHealth, Value::Null).map(|t| t.len()).map_err(|e| e.to_string())
        };
        assert_eq!(vraag(30_000), Ok(20_000));
        assert!(vraag(1_000).is_err_and(|t| t.contains("te groot")));
    }

    #[test]
    fn sender_trage_server_stopt_op_de_tijdsgrens() {
        // Stil, en druppelend: elke 20 ms een byte, zodat alleen een grens over
        // het hele verzoek helpt.
        let stil = start(|_, _, _| std::thread::sleep(Duration::from_secs(20)));
        let druppel = start(|_, _, s| {
            let _ = s.stroom.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
            while s.stroom.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        for server in [stil, druppel] {
            let rpc = client_met_grenzen(server.url.clone(), Duration::from_millis(300), MAX_ANTWOORD_BYTES).unwrap();
            let begin = Instant::now();
            let tekst = slotfout(&rpc);
            assert!(tekst.contains("time-out"), "{tekst}");
            assert!(begin.elapsed() < Duration::from_secs(5), "{:?}", begin.elapsed());
            assert_eq!(server.verzoeken().len(), 1);
        }
    }

    // De standaardclient gebruikt echt 10 seconden (deze test duurt zo lang).
    #[test]
    fn sender_standaard_tijdsgrens_is_tien_seconden() {
        let server = start(|_, _, _| std::thread::sleep(Duration::from_secs(40)));
        let begin = Instant::now();
        slotfout(&client(&server.url));
        let duur = begin.elapsed();
        assert!(duur >= Duration::from_millis(9_900) && duur < Duration::from_secs(14), "{duur:?}");
    }

    // De server sluit zonder antwoord, op de eerste en op een volgende
    // aanroep: geen herhaling, en geen hergebruikte verbinding.
    #[test]
    fn sender_verbroken_verbinding_wordt_niet_herhaald() {
        let server = start(|_, n, s| {
            if n == 0 {
                // Zonder "connection: close": de client mag hem openhouden.
                s.antwoord("HTTP/1.1 200 OK\r\ncontent-length: 24\r\n\r\n{\"id\":\"@ID@\",\"result\":1}");
                // Een tweede verzoek op deze verbinding telt niet als nieuw.
                let mut b = [0u8; 1];
                assert_eq!(s.stroom.read(&mut b).unwrap_or(0), 0);
            }
        });
        let rpc = client(&server.url);
        assert_eq!(rpc.get_slot().unwrap(), 1);
        slotfout(&rpc);
        assert_eq!(server.verzoeken().len(), 2);
    }

    #[test]
    fn sender_jsonrpc_fout_behoudt_code_bericht_en_data() {
        let fout = |lichaam: &str| {
            let server = vast(ok(&format!(r#"{{"jsonrpc":"2.0","id":0,"error":{lichaam}}}"#)));
            let fout = client(&server.url).get_slot().expect_err("verwacht een fout");
            match *fout.kind {
                ClientErrorKind::RpcError(RpcError::RpcResponseError { code, message, data }) => (code, message, data),
                andere => panic!("verwacht RpcResponseError, kreeg {andere:?}"),
            }
        };
        let (code, bericht, data) = fout(r#"{"code":-32002,"message":"nep","data":{"err":"AccountNotFound","logs":["regel"]}}"#);
        assert_eq!((code, bericht.as_str()), (-32002, "nep"));
        match data {
            RpcResponseErrorData::SendTransactionPreflightFailure(r) => {
                assert!(r.err.is_some());
                assert_eq!(r.logs, Some(vec!["regel".to_string()]));
            }
            andere => panic!("verwacht preflightdata, kreeg {andere:?}"),
        }
        let (code, _, data) = fout(r#"{"code":-32005,"message":"nep","data":{"numSlotsBehind":9}}"#);
        assert_eq!(code, -32005);
        assert!(matches!(data, RpcResponseErrorData::NodeUnhealthy { num_slots_behind: Some(9) }), "{data:?}");
        for lichaam in [
            r#"{"code":-32002,"message":"nep"}"#,
            r#"{"code":-32002,"message":"nep","data":[1]}"#,
            // De velden van het preflightresultaat als array: geen weigering.
            r#"{"code":-32002,"message":"nep","data":["AccountNotFound",null,null,null,null,null,null,null,null,null,null,null,null,null]}"#,
            r#"{"code":-32602,"message":"nep","data":{"x":1}}"#,
        ] {
            assert!(matches!(fout(lichaam).2, RpcResponseErrorData::Empty), "{lichaam}");
        }
    }

    // De URL met sleutel staat niet in een transportfout en niet in url().
    #[test]
    fn sender_lekt_de_url_niet() {
        let dicht = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/?api-key=nepsleutel", l.local_addr().unwrap())
        };
        for url in [dicht.as_str(), "geen url nepsleutel", "ftp://127.0.0.1/?api-key=nepsleutel"] {
            slotfout(&client(url));
        }
        assert!(!client(&dicht).url().contains("nepsleutel"));
    }

    // https: de client begint een TLS-handshake (record type 0x16). Verder dan
    // dit gaat de test niet; certificaatcontrole is hier niet getest.
    #[test]
    fn sender_https_begint_een_tls_handshake() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/?api-key=nepsleutel", l.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut b = [0u8; 1];
            l.accept().unwrap().0.read_exact(&mut b).unwrap();
            b[0]
        });
        slotfout(&client(&url));
        assert_eq!(server.join().unwrap(), 0x16);
    }

    #[test]
    fn sender_client_gebruikt_finalized() {
        assert!(client("http://127.0.0.1:1").commitment().is_finalized());
    }

    // Het antwoord hoort bij het verzoek: het id telt per client op en elk
    // ander id is een fout, ook als de rest van het antwoord goed is.
    #[test]
    fn sender_eist_het_id_van_het_verzoek() {
        let server = vast(ok(r#"{"id":"@ID@","result":42}"#));
        let rpc = client(&server.url);
        assert_eq!((rpc.get_slot().unwrap(), rpc.get_slot().unwrap()), (42, 42));
        // Antwoord op het eerste verzoek, herhaald op het tweede.
        let rpc = client(&vast(ok(r#"{"id":0,"result":42}"#)).url);
        assert_eq!(rpc.get_slot().unwrap(), 42);
        assert!(slotfout(&rpc).contains("id hoort niet bij dit verzoek"));
        for id in [r#""id":1,"#, r#""id":"0","#, r#""id":null,"#, r#""id":0.0,"#, r#""id":[0],"#, ""] {
            let tekst = slotfout(&client(&vast(ok(&format!(r#"{{{id}"result":42}}"#))).url));
            assert!(tekst.contains("id hoort niet bij dit verzoek"), "{id}: {tekst}");
        }
    }

    #[test]
    fn sender_error_die_geen_object_is_is_een_ongeldig_antwoord() {
        for fout in [r#"[-32602,"x"]"#, r#""x""#, "-32602", "true", "false", "[]"] {
            let tekst = slotfout(&client(&vast(ok(&format!(r#"{{"id":"@ID@","error":{fout}}}"#))).url));
            assert!(tekst.contains("error is geen object"), "{fout}: {tekst}");
        }
    }

    // Niets in de app zet TLS-controle uit of vervangt de vertrouwde
    // certificaten: ook niet in tests of in een later bestand. De namen staan
    // hier in delen, anders vindt de test zichzelf.
    #[test]
    fn sender_brontest_geen_uitgezette_tls_controle() {
        let map = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut bestanden: Vec<_> = std::fs::read_dir(map.join("src")).unwrap().map(|b| b.unwrap().path()).collect();
        bestanden.push(map.join("build.rs"));
        assert!(bestanden.len() > 9, "bronbestanden niet gevonden");
        let verboden = [
            ["dan", "ger"].concat(),
            ["use_preconfigured", "_tls"].concat(),
            ["add_root", "_certificate"].concat(),
            ["tls_built_in", "_root_certs"].concat(),
        ];
        for pad in bestanden {
            assert!(pad.is_file(), "submap in src: neem die hier op: {pad:?}");
            let bron = std::fs::read_to_string(&pad).unwrap().to_lowercase();
            for woord in &verboden {
                assert!(!bron.contains(woord.as_str()), "{} bevat {woord}", pad.display());
            }
        }
    }

    // Al het RPC-verkeer via deze module: nergens anders een RpcClient met het
    // transport van de bibliotheek.
    #[test]
    fn sender_is_het_enige_transport_in_de_app() {
        let bronnen = [
            ("challenge", include_str!("challenge.rs")),
            ("execute", include_str!("execute.rs")),
            ("fee_payer", include_str!("fee_payer.rs")),
            ("lib", include_str!("lib.rs")),
            ("openstaand", include_str!("openstaand.rs")),
            ("main", include_str!("main.rs")),
            ("passkey_ctap", include_str!("passkey_ctap.rs")),
            ("rpc", include_str!("rpc.rs")),
            ("secp256r1", include_str!("secp256r1.rs")),
        ];
        let map = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        assert_eq!(std::fs::read_dir(map).unwrap().count(), bronnen.len() + 1, "nieuw bronbestand: neem het hier op");
        for (naam, bron) in bronnen {
            let bron = bron.split("#[cfg(test)]\nmod tests").next().unwrap();
            for verboden in ["RpcClient::new", "HttpSender", "reqwest"] {
                assert!(!bron.contains(verboden), "{naam}.rs gebruikt {verboden}");
            }
        }
        assert!(include_str!("rpc.rs").contains("devnet_rpc_url().and_then(client_voor_url)"));
    }
}
