mod challenge;
mod execute;
mod fee_payer;
mod openstaand;
mod passkey_ctap;
mod rpc;
mod rpc_sender;
mod secp256r1;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(fee_payer::FeePayerState::default())
        .setup(|app| {
            openstaand::bij_start(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            fee_payer::setup_fee_payer,
            fee_payer::unlock_fee_payer,
            fee_payer::fee_payer_exists,
            fee_payer::request_fee_payer_airdrop,
            execute::prepare_execute_challenge,
            execute::execute_action,
            openstaand::openstaande_transactie,
            openstaand::controleer_openstaande_transactie,
            openstaand::geef_openstaande_transactie_vrij,
            openstaand::laatste_betaling,
            passkey_ctap::register_passkey,
            passkey_ctap::sign_with_passkey,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
