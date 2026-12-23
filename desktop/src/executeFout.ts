import { errorKind, errorText } from "./errorText";

/**
 * STATUS.md sectie 206 en 207. Regels voor een fout uit execute_action.
 *
 * `BevestigingOnbekend` betekent: de transactie is mogelijk al uitgevoerd.
 * Dat is geen "mislukt". De melding uit Rust bevat de volledige handtekening
 * op een eigen regel (kopieerbaar in #output). De blokkade zelf zit niet hier:
 * Rust bewaart de transactie en main.ts vraagt na elke uitvoering de stand op
 * (openstaandeTransactie.ts).
 *
 * Elke andere fout blijft zoals voorheen: "FOUT bij execute_action: ...".
 * Deze functie gooit nooit (errorText en errorKind gooien nooit).
 */
export const EXECUTE_GEBLOKKEERD_TEKST =
  "Execute staat uit: er staat een transactie open die mogelijk al uitgevoerd is. " +
  "De app bewaart hem, ook na herstarten. Klik op 'Status controleren'.";

/** Rust gaf (nog) geen bruikbaar antwoord: dan is niet bekend of er iets openstaat. */
export const EXECUTE_STAND_ONBEKEND_TEKST =
  "Execute staat uit: het is niet bekend of er nog een transactie openstaat. " +
  "Klik op 'Status controleren' om het opnieuw te vragen.";

export const EXECUTE_LOOPT_TEKST =
  "Er loopt al een uitvoering. Wacht op het resultaat; deze goedkeuring is niet gebruikt.";

/** Sectie 209: de Execute-kaart zou anders de ontgrendelkaart wissen. */
export const EXECUTE_FEE_PAYER_TEKST =
  "Execute staat uit: ontgrendel eerst je fee-payer-sleuteltje, of maak het aan, op de kaart hieronder. " +
  "Staat daar geen kaart, start de app dan opnieuw.";

export const EXECUTE_KAART_OPEN_TEKST = "Er staat al een Execute-kaart open. Bevestig of weiger die eerst.";

export function executeFoutRegels(err: unknown): string[] {
  const message = errorText(err);
  if (errorKind(err) === "BevestigingOnbekend") {
    return ["BEVESTIGING ONBEKEND (niet als mislukt behandelen):", message, EXECUTE_GEBLOKKEERD_TEKST];
  }
  return ["FOUT bij execute_action: " + message];
}
