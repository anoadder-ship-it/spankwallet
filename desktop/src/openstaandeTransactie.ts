import { invoke } from "@tauri-apps/api/core";
import { errorText } from "./errorText";

/**
 * STATUS.md sectie 207. Weergave van de openstaande transactie die Rust op
 * schijf bewaart (desktop/src-tauri/src/openstaand.rs). Rust beslist: execute_action
 * weigert zelf zolang er een record is, en controleert zelf wat er voor het
 * vrijgeven is overgetypt. Dit deel toont de stand en zet de knop uit.
 */
export type OpenstaandInfo =
  | { soort: "geen" }
  | { soort: "openstaand"; handtekening: string; wallet: string; tijdstip: number }
  | { soort: "onleesbaar"; reden: string }
  // Alleen in de interface: Rust gaf (nog) geen bruikbaar antwoord.
  | { soort: "onbekend"; reden: string };

export const NOG_NIET_OPGEVRAAGD: OpenstaandInfo = {
  soort: "onbekend",
  reden: "De app controleert nog of er een transactie openstaat.",
};

/** Alles wat niet herkend wordt, blokkeert. Deze functie gooit nooit. */
export async function haalOpenstaandOp(): Promise<OpenstaandInfo> {
  try {
    const info = await invoke<OpenstaandInfo>("openstaande_transactie");
    switch (info?.soort) {
      case "geen":
      case "openstaand":
      case "onleesbaar":
        return info;
      default:
        return { soort: "onbekend", reden: "Onverwacht antwoord op de vraag of er een transactie openstaat." };
    }
  } catch (err: unknown) {
    return { soort: "onbekend", reden: "Niet te controleren of er een transactie openstaat: " + errorText(err) };
  }
}

const WAARSCHUWING =
  "Zoek de transactie eerst op in een explorer (devnet). Is hij uitgevoerd en keur je daarna opnieuw goed, " +
  "dan betaal je dubbel. Alleen als je zeker weet dat hij niet is uitgevoerd en niet meer kan landen: typ hieronder ";

function el(id: string): HTMLElement {
  return document.getElementById(id)!;
}

/** Vult het paneel; alles via textContent, dus geen HTML uit Rust of een record. */
export function toonOpenstaand(info: OpenstaandInfo): void {
  el("openstaand").hidden = info.soort === "geen";
  el("openstaand-vrijgeven").hidden = info.soort !== "openstaand" && info.soort !== "onleesbaar";
  el("openstaand-handtekening").textContent = info.soort === "openstaand" ? info.handtekening : "";
  (el("openstaand-invoer") as HTMLInputElement).value = "";
  switch (info.soort) {
    case "geen":
      return;
    case "openstaand":
      el("openstaand-tekst").textContent =
        `Deze transactie (wallet ${info.wallet}, verstuurd rond ${new Date(info.tijdstip * 1000).toLocaleString("nl-NL")}) ` +
        "is mogelijk al uitgevoerd. Execute staat uit tot de uitkomst vaststaat. Handtekening:";
      el("openstaand-waarschuwing").textContent = WAARSCHUWING + "de eerste 8 tekens van de handtekening over.";
      return;
    case "onleesbaar":
      el("openstaand-tekst").textContent =
        "Er staat een transactie open, maar het bewaarde record is niet te lezen. Execute staat uit. " + info.reden;
      el("openstaand-waarschuwing").textContent =
        "Kijk ook naar de laatste transacties van je wallet. " + WAARSCHUWING + "het woord VRIJGEVEN over.";
      return;
    case "onbekend":
      el("openstaand-tekst").textContent = info.reden + " Execute staat uit.";
  }
}

interface Controleuitslag {
  uitkomst: string;
  melding: string;
}

export async function controleerStatus(): Promise<string> {
  try {
    return (await invoke<Controleuitslag>("controleer_openstaande_transactie")).melding;
  } catch (err: unknown) {
    return "Statuscontrole mislukt: " + errorText(err);
  }
}

export async function geefVrij(bevestiging: string): Promise<string> {
  try {
    await invoke<void>("geef_openstaande_transactie_vrij", { bevestiging });
    return "Openstaande transactie handmatig vrijgegeven.";
  } catch (err: unknown) {
    return "Vrijgeven mislukt: " + errorText(err);
  }
}
