import { invoke } from "@tauri-apps/api/core";
import { errorText } from "./errorText";

/**
 * STATUS.md sectie 209. De laatste bevestigde betaling, die Rust op schijf zet
 * vóór het openstaande record verdwijnt (desktop/src-tauri/src/openstaand.rs).
 * Alleen om te tonen: niets hier zet Execute aan of uit.
 */
export type LaatsteBetalingInfo =
  | { soort: "geen" }
  | {
      soort: "betaling";
      handtekening: string;
      wallet: string;
      // null als het record nog van vóór sectie 209 was.
      ontvanger: string | null;
      bedragLamports: string | null;
      tijdstip: number;
    }
  | { soort: "onleesbaar"; reden: string };

/** Gooit nooit; alles wat niet te lezen is, wordt gemeld. */
export async function haalLaatsteBetalingOp(): Promise<LaatsteBetalingInfo> {
  try {
    const info = await invoke<LaatsteBetalingInfo>("laatste_betaling");
    switch (info?.soort) {
      case "geen":
      case "betaling":
      case "onleesbaar":
        return info;
      default:
        return { soort: "onleesbaar", reden: "Onverwacht antwoord." };
    }
  } catch (err: unknown) {
    return { soort: "onleesbaar", reden: errorText(err) };
  }
}

/** Lamports als SOL, exact (geen afronding) en met een komma. */
export function lamportsAlsSol(lamports: string): string {
  const cijfers = lamports.padStart(10, "0");
  const rest = cijfers.slice(-9).replace(/0+$/, "");
  return cijfers.slice(0, -9) + (rest ? "," + rest : "") + " SOL";
}

function el(id: string): HTMLElement {
  return document.getElementById(id)!;
}

const NIET_BEWAARD = "niet bewaard (betaling uit een oudere versie van de app)";

/** Vult het blok; alles via textContent. */
export function toonLaatsteBetaling(info: LaatsteBetalingInfo): void {
  const betaling = info.soort === "betaling" ? info : null;
  el("laatste-betaling").hidden = info.soort === "geen";
  el("laatste-gegevens").hidden = !betaling;
  el("laatste-melding").hidden = info.soort !== "onleesbaar";
  el("laatste-melding").textContent =
    info.soort === "onleesbaar"
      ? "De laatste betaling is niet te lezen. Kijk in een explorer voor je opnieuw betaalt. " + info.reden
      : "";
  el("laatste-datum").textContent = betaling ? new Date(betaling.tijdstip * 1000).toLocaleString("nl-NL") : "";
  el("laatste-bedrag").textContent = betaling
    ? betaling.bedragLamports === null
      ? NIET_BEWAARD
      : lamportsAlsSol(betaling.bedragLamports)
    : "";
  el("laatste-ontvanger").textContent = betaling ? (betaling.ontvanger ?? NIET_BEWAARD) : "";
  el("laatste-wallet").textContent = betaling ? betaling.wallet : "";
  el("laatste-handtekening").textContent = betaling ? betaling.handtekening : "";
}
