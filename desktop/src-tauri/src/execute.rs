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
use crate::fee_payer::{fee_payer_pubkey, sign_with_fee_payer, FeePayerState};
use crate::rpc::{rpc_client, rpc_error_text};
use crate::secp256r1::{build_secp256r1_instruction, der_signature_to_raw_low_s};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use solana_rpc_client::api::config::{RpcAccountInfoConfig, UiAccountEncoding};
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
use std::str::FromStr;
use tauri::State;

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
    let config = RpcAccountInfoConfig {
        encoding: Some(UiAccountEncoding::Base64Zstd),
        commitment: Some(rpc.commitment()),
        data_slice: None,
        min_context_slot: None,
    };
    let ui_account = rpc
        .get_ui_account_with_config(pubkey, config)
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?
        .value
        .ok_or_else(|| ExecuteError::RpcError(format!("AccountNotFound: pubkey={pubkey}")))?;
    ui_account
        .decode()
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
    input: ExecuteActionInput,
    fee_payer_state: State<'_, FeePayerState>,
) -> Result<ExecuteActionResult, ExecuteError> {
    let wallet_pubkey = parse_pubkey("wallet_pda", &input.wallet_pda)?;
    let recipient_pubkey = parse_pubkey("recipient", &input.recipient)?;
    let vault_pubkey = derive_vault_pda(&wallet_pubkey);
    let passkeys_pubkey = derive_passkeys_pda(&wallet_pubkey);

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

    let mut execute_data = Vec::new();
    execute_data.extend_from_slice(&EXECUTE_DISCRIMINATOR);
    execute_data.extend_from_slice(&input.amount_lamports.to_le_bytes());
    execute_data.extend_from_slice(&action_nonce_le_bytes(input.action_nonce));
    execute_data.extend_from_slice(&(client_data_json.len() as u32).to_le_bytes());
    execute_data.extend_from_slice(&client_data_json);

    let execute_ix = Instruction {
        program_id: SPANKWALLET_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(wallet_pubkey, false),
            AccountMeta::new(vault_pubkey, false),
            AccountMeta::new(recipient_pubkey, false),
            AccountMeta::new_readonly(passkeys_pubkey, false),
            AccountMeta::new_readonly(sysvar::instructions::ID, false),
        ],
        data: execute_data,
    };

    let fee_payer_pubkey_str = fee_payer_pubkey(&fee_payer_state)?;
    let fee_payer_pubkey_parsed = parse_pubkey("fee_payer", &fee_payer_pubkey_str)?;

    let rpc = rpc_client().map_err(ExecuteError::RpcError)?;
    let fee_payer_balance = rpc
        .get_balance(&fee_payer_pubkey_parsed)
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;
    // 5000 lamports is de standaard basis-fee per handtekening - een grove,
    // vroege check vóór we een dure RPC-round-trip riskeren; de daadwerkelijke
    // fee wordt hierna nog een keer door de RPC zelf gevalideerd.
    if fee_payer_balance < 5000 {
        return Err(ExecuteError::InsufficientFeePayerBalance);
    }

    let recent_blockhash: Hash = rpc
        .get_latest_blockhash()
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;

    let message = Message::new_with_blockhash(
        &[secp256r1_ix, execute_ix],
        Some(&fee_payer_pubkey_parsed),
        &recent_blockhash,
    );
    let message_bytes = message.serialize();
    let fee_payer_signature_bytes = sign_with_fee_payer(&fee_payer_state, message_bytes)?;

    let mut transaction = Transaction::new_unsigned(message);
    transaction.signatures = vec![Signature::from(fee_payer_signature_bytes)];

    let signature = rpc
        .send_and_confirm_transaction(&transaction)
        .map_err(|e| ExecuteError::RpcError(rpc_error_text(&e)))?;

    Ok(ExecuteActionResult {
        signature: signature.to_string(),
    })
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
}
