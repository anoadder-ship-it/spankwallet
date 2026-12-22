import { errorKind, errorText } from "./errorText";

/**
 * STATUS.md sectie 206. Weergave van een fout uit execute_action.
 *
 * `BevestigingOnbekend` betekent: de transactie is mogelijk al uitgevoerd.
 * Dat is geen "mislukt". De melding uit Rust bevat de volledige handtekening
 * op een eigen regel (kopieerbaar in #output). Daarna blijft Execute uit tot
 * de app opnieuw start, zodat niet met een paar klikken opnieuw goedgekeurd
 * wordt terwijl de eerste transactie mogelijk al uitgevoerd is. De app bewaart
 * de handtekening niet, dus de tekst zegt: kopieer hem vóór het herstarten.
 *
 * Elke andere fout blijft zoals voorheen: "FOUT bij execute_action: ...".
 * Deze functie gooit nooit (errorText en errorKind gooien nooit).
 */
export interface ExecuteFoutWeergave {
  regels: string[];
  executeBlokkeren: boolean;
}

export const EXECUTE_GEBLOKKEERD_TEKST =
  "Execute staat uit tot je de app opnieuw start: de vorige transactie is mogelijk al uitgevoerd. " +
  "Kopieer eerst de handtekening hierboven: na herstarten is die weg. " +
  "Controleer hem daarna (bijvoorbeeld in een explorer) voordat je opnieuw goedkeurt.";

export const EXECUTE_LOOPT_TEKST =
  "Er loopt al een uitvoering. Wacht op het resultaat; deze goedkeuring is niet gebruikt.";

export function executeFoutWeergave(err: unknown): ExecuteFoutWeergave {
  const message = errorText(err);
  if (errorKind(err) === "BevestigingOnbekend") {
    return {
      regels: ["BEVESTIGING ONBEKEND (niet als mislukt behandelen):", message, EXECUTE_GEBLOKKEERD_TEKST],
      executeBlokkeren: true,
    };
  }
  return { regels: ["FOUT bij execute_action: " + message], executeBlokkeren: false };
}
