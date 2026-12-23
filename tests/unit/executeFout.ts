import { assert } from "chai";
import { EXECUTE_GEBLOKKEERD_TEKST, EXECUTE_STAND_ONBEKEND_TEKST, executeFoutRegels } from "../../desktop/src/executeFout";

/**
 * STATUS.md sectie 206: weergave van een fout uit execute_action
 * (desktop/src/executeFout.ts). BevestigingOnbekend is geen "mislukt": de
 * volledige handtekening staat op een eigen regel. Dat Execute uit gaat, test
 * openstaandeTransactie.ts.
 * Vaste nephandtekening (64 bytes 0x55, base58), geen echte transactie.
 */
const NEP_HANDTEKENING =
  "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU";

const ONBEKEND = {
  kind: "BevestigingOnbekend",
  message:
    "Bevestiging onbekend: de transactie is mogelijk al uitgevoerd. De app bewaart deze handtekening, ook na herstarten, en Execute blijft uit tot de uitkomst vaststaat. Controleer de status:\n" +
    NEP_HANDTEKENING +
    "\n(reden: geen bevestiging op Finalized binnen 60s; nog geen status)",
};

describe("executeFoutRegels (desktop, §206, §207)", () => {
  it("BevestigingOnbekend: niet als mislukt, handtekening volledig op een eigen regel, verwijzing naar de controle", () => {
    const w = executeFoutRegels(ONBEKEND);
    assert.notMatch(w[0], /^FOUT/);
    assert.match(w[0], /BEVESTIGING ONBEKEND/);
    const alleRegels = w.join("\n").split("\n");
    assert.include(alleRegels, NEP_HANDTEKENING);
    assert.include(w, EXECUTE_GEBLOKKEERD_TEKST);
    assert.match(EXECUTE_GEBLOKKEERD_TEKST, /ook na herstarten/);
    assert.match(EXECUTE_GEBLOKKEERD_TEKST, /Status controleren/);
    assert.notInclude(w.join("\n"), "FOUT bij execute_action");
  });

  it("is de stand onbekend, dan zegt de tekst niet dat er een transactie openstaat", () => {
    assert.match(EXECUTE_STAND_ONBEKEND_TEKST, /^Execute staat uit: /);
    assert.match(EXECUTE_STAND_ONBEKEND_TEKST, /niet bekend of/);
    assert.match(EXECUTE_STAND_ONBEKEND_TEKST, /Status controleren/);
    assert.notMatch(EXECUTE_STAND_ONBEKEND_TEKST, /er staat een transactie open|mogelijk al uitgevoerd/);
  });

  it("andere fouten blijven zoals voorheen", () => {
    for (const err of [
      { kind: "RpcError", message: "RPC response error -32002: nep" },
      { kind: "TransactieMislukt", message: "Transactie mislukt (status Finalized): nep. Handtekening:\n" + NEP_HANDTEKENING },
      { kind: "ChallengeMismatch" },
      new Error("los"),
    ]) {
      const w = executeFoutRegels(err);
      assert.lengthOf(w, 1);
      assert.match(w[0], /^FOUT bij execute_action: /);
    }
  });

  it("gooit nooit, ook niet bij vreemde invoer", () => {
    const gooier = {
      get kind(): string {
        throw new Error("getter");
      },
      get message(): string {
        throw new Error("getter");
      },
    };
    for (const err of [undefined, null, 7, "tekst", gooier, { kind: 1, message: 2 }]) {
      const w = executeFoutRegels(err);
      assert.lengthOf(w, 1);
    }
  });
});
