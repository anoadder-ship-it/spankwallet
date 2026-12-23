import { invoke } from "@tauri-apps/api/core";
import { createSpankWalletPasskey } from "./passkey";
import { showExecutePreview } from "./executePreview";
import { runExecuteAction } from "./executeAction";
import { showFeePayerSetupCard } from "./feePayerSetupCard";
import { showFeePayerUnlockCard } from "./feePayerUnlockCard";
import {
  EXECUTE_FEE_PAYER_TEKST,
  EXECUTE_GEBLOKKEERD_TEKST,
  EXECUTE_KAART_OPEN_TEKST,
  EXECUTE_LOOPT_TEKST,
  EXECUTE_STAND_ONBEKEND_TEKST,
  executeFoutRegels,
} from "./executeFout";
import {
  controleerStatus,
  geefVrij,
  haalOpenstaandOp,
  NOG_NIET_OPGEVRAAGD,
  toonOpenstaand,
  type OpenstaandInfo,
} from "./openstaandeTransactie";
import { haalLaatsteBetalingOp, toonLaatsteBetaling } from "./laatsteBetaling";
import { PublicKey } from "@solana/web3.js";

const RP_ID = window.location.hostname || "localhost";
const RP_ORIGIN = window.location.origin;

let lastCredentialId: Uint8Array | null = null;
let lastPasskeyPublicKey: Uint8Array | null = null;
// §207: de stand uit Rust. Alleen "geen" laat Execute toe; tot het eerste
// antwoord binnen is, staat Execute uit.
let openstaand: OpenstaandInfo = NOG_NIET_OPGEVRAAGD;
// §206: er loopt nooit meer dan één uitvoering. §207: ook geen statuscontrole
// of vrijgave tegelijk.
let executeLoopt = false;
// §209: alle kaarten delen één plek in de pagina, dus een nieuwe kaart wist de
// vorige. Daarom pas Execute als de kaarten van de fee-payer klaar zijn, en
// nooit twee Execute-kaarten.
let feePayerKlaar = false;
let executeKaartOpen = false;

// Waarom Execute nu niet mag, of null als het mag.
function executeWeigering(): string | null {
  if (executeLoopt) return EXECUTE_LOOPT_TEKST;
  if (executeKaartOpen) return EXECUTE_KAART_OPEN_TEKST;
  if (openstaand.soort === "onbekend") return EXECUTE_STAND_ONBEKEND_TEKST;
  if (openstaand.soort !== "geen") return EXECUTE_GEBLOKKEERD_TEKST;
  if (!feePayerKlaar) return EXECUTE_FEE_PAYER_TEKST;
  return null;
}

function werkExecuteKnopBij(): void {
  (document.getElementById("execute-btn") as HTMLButtonElement).disabled =
    !lastPasskeyPublicKey || executeWeigering() !== null;
  for (const id of ["openstaand-status-btn", "openstaand-vrijgeven-btn"]) {
    (document.getElementById(id) as HTMLButtonElement).disabled = executeLoopt;
  }
}

// Alleen tonen. Een laat antwoord van een eerdere vraag telt niet meer.
let laatsteVraag = 0;
async function ververLaatsteBetaling(): Promise<void> {
  const vraag = ++laatsteVraag;
  const info = await haalLaatsteBetalingOp();
  if (vraag === laatsteVraag) toonLaatsteBetaling(info);
}

// Haalt de stand bij Rust op en werkt paneel en knoppen bij. Gooit niet. Op de
// laatste betaling wordt niet gewacht: die mag Execute niet ophouden.
async function ververs(): Promise<void> {
  void ververLaatsteBetaling();
  openstaand = await haalOpenstaandOp();
  toonOpenstaand(openstaand);
  werkExecuteKnopBij();
}

// Statuscontrole of vrijgave: één tegelijk, en niet tijdens een uitvoering.
async function metOpenstaand(actie: () => Promise<string>): Promise<void> {
  if (executeLoopt) return;
  executeLoopt = true;
  werkExecuteKnopBij();
  try {
    log(await actie());
    await ververs();
  } finally {
    executeLoopt = false;
    werkExecuteKnopBij();
  }
}

const outputEl = () => document.getElementById("output")!;

function log(line: string): void {
  outputEl().textContent += line + "\n";
}

async function bootstrapFeePayer(): Promise<void> {
  log("Fee-payer-status controleren...");
  const exists = await invoke<boolean>("fee_payer_exists");
  if (exists) {
    log("Bestaand fee-payer-snapshot gevonden - ontgrendelen.");
    const pubkey = await showFeePayerUnlockCard();
    log("Fee-payer ontgrendeld: " + pubkey);
  } else {
    log("Geen fee-payer-snapshot gevonden - eenmalige installatie.");
    const pubkey = await showFeePayerSetupCard();
    log("Fee-payer aangemaakt: " + pubkey);
  }
  feePayerKlaar = true;
  werkExecuteKnopBij();
}

async function registerPasskey(): Promise<void> {
  const pin = window.prompt("PIN van je externe FIDO2-hardware-sleutel:");
  if (!pin) {
    log("Registratie geannuleerd - geen PIN ingevoerd.");
    return;
  }
  log("Stap 1: nieuwe passkey registreren voor deze Tauri-webview (rpId=" + RP_ID + ")...");
  log("ctap-hid-fido2 wordt rechtstreeks vanuit Rust aangeroepen (WebKitGTK heeft geen eigen");
  log("navigator.credentials, en tauri-plugin-webauthn/authenticator-rs bleek structureel te");
  log("hangen op deze machine - zie STATUS.md sectie 75) - raak je hardware-sleutel aan");
  log("wanneer gevraagd.");
  try {
    const result = await createSpankWalletPasskey(RP_ID, "spankwallet-desktop", RP_ORIGIN, pin);
    lastCredentialId = result.credentialId;
    lastPasskeyPublicKey = result.compressedPublicKey;

    const pubkeyHex = Array.from(result.compressedPublicKey)
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
    log("Passkey geregistreerd. Gecomprimeerde publieke sleutel (hex, 33 bytes):");
    log(pubkeyHex);
    log("");
    log("Voeg deze sleutel nu toe aan een bestaande wallet via de browser-client's");
    log("add_passkey-flow (secties 11-15), ondertekend door PASSKEY 1. Vul daarna");
    log("hierboven het wallet-PDA-adres in en klik op stap 2.");

    werkExecuteKnopBij();
  } catch (err) {
    log("FOUT bij passkey-registratie: " + String(err));
    console.error(err);
  }
}

async function runExecute(): Promise<void> {
  const weigering = executeWeigering();
  if (weigering) {
    log(weigering);
    return;
  }
  if (!lastCredentialId || !lastPasskeyPublicKey) {
    log("Registreer eerst een passkey (stap 1).");
    return;
  }
  const walletPdaInput = document.getElementById("wallet-pda-input") as HTMLInputElement;
  const walletPda = walletPdaInput.value.trim();
  if (!walletPda) {
    log("Vul eerst het wallet-PDA-adres in.");
    return;
  }
  try {
    new PublicKey(walletPda);
  } catch {
    log("Ongeldig wallet-PDA-adres.");
    return;
  }

  log("Stap 2: execute-bevestigingskaart tonen...");
  executeKaartOpen = true;
  werkExecuteKnopBij();
  const choice = await showExecutePreview().finally(() => {
    executeKaartOpen = false;
    werkExecuteKnopBij();
  });
  if (!choice) {
    log("Geweigerd in de bevestigingskaart - execute_action NIET aangeroepen.");
    return;
  }

  log(
    "Bevestigd: " + choice.amountLamports.toString() + " lamports naar " + choice.recipient.toBase58() + "."
  );

  const pin = window.prompt("PIN van je externe FIDO2-hardware-sleutel:");
  if (!pin) {
    log("Geannuleerd - geen PIN ingevoerd.");
    return;
  }
  // Opnieuw controleren: terwijl de kaart open stond, kan een statuscontrole
  // begonnen zijn of de stand veranderd. Tussen deze controle en
  // runExecuteAction staat bewust geen await.
  const weigeringNu = executeWeigering();
  if (weigeringNu) {
    log(weigeringNu);
    return;
  }
  executeLoopt = true;
  werkExecuteKnopBij();
  log("ctap-hid-fido2 wordt rechtstreeks vanuit Rust aangeroepen - raak je hardware-sleutel");
  log("aan wanneer gevraagd.");

  try {
    const signature = await runExecuteAction({
      walletPda,
      recipient: choice.recipient.toBase58(),
      amountLamports: choice.amountLamports,
      origin: RP_ORIGIN,
      rpId: RP_ID,
      credentialId: lastCredentialId,
      passkeyCompressedPublicKey: lastPasskeyPublicKey,
      pin,
    });
    log("SUCCES - execute-transactie bevestigd op devnet. Signature:");
    log(signature);
  } catch (err: any) {
    for (const regel of executeFoutRegels(err)) log(regel);
    console.error(err);
  } finally {
    // Na elke uitkomst, ook na succes: Rust weet of er nog iets openstaat. Tot
    // dat antwoord er is, blijft executeLoopt staan.
    await ververs();
    executeLoopt = false;
    werkExecuteKnopBij();
  }
}

window.addEventListener("DOMContentLoaded", () => {
  document.getElementById("register-passkey-btn")!.addEventListener("click", () => {
    registerPasskey();
  });
  document.getElementById("execute-btn")!.addEventListener("click", () => {
    runExecute();
  });
  document.getElementById("openstaand-status-btn")!.addEventListener("click", () => {
    metOpenstaand(controleerStatus);
  });
  document.getElementById("openstaand-vrijgeven-btn")!.addEventListener("click", () => {
    const invoer = document.getElementById("openstaand-invoer") as HTMLInputElement;
    metOpenstaand(() => geefVrij(invoer.value.trim()));
  });
  ververs();

  bootstrapFeePayer().catch((err) => {
    log("FOUT bij fee-payer-bootstrap: " + String(err));
    console.error(err);
  });
});
