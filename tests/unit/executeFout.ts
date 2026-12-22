import { assert } from "chai";
import { EXECUTE_GEBLOKKEERD_TEKST, executeFoutWeergave } from "../../desktop/src/executeFout";

/**
 * STATUS.md sectie 206: weergave van een fout uit execute_action
 * (desktop/src/executeFout.ts). BevestigingOnbekend is geen "mislukt": de
 * volledige handtekening staat op een eigen regel en Execute gaat uit.
 * Vaste nephandtekening (64 bytes 0x55, base58), geen echte transactie.
 */
const NEP_HANDTEKENING =
  "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU";

const ONBEKEND = {
  kind: "BevestigingOnbekend",
  message:
    "Bevestiging onbekend: de transactie is mogelijk al uitgevoerd. Kopieer eerst deze handtekening (na herstarten van de app is die weg) en controleer hem voordat je opnieuw goedkeurt:\n" +
    NEP_HANDTEKENING +
    "\n(reden: geen bevestiging op Finalized binnen 60s; nog geen status)",
};

describe("executeFoutWeergave (desktop, §206)", () => {
  it("BevestigingOnbekend: niet als mislukt, handtekening volledig op een eigen regel, Execute uit", () => {
    const w = executeFoutWeergave(ONBEKEND);
    assert.isTrue(w.executeBlokkeren);
    assert.notMatch(w.regels[0], /^FOUT/);
    assert.match(w.regels[0], /BEVESTIGING ONBEKEND/);
    const alleRegels = w.regels.join("\n").split("\n");
    assert.include(alleRegels, NEP_HANDTEKENING);
    assert.include(w.regels, EXECUTE_GEBLOKKEERD_TEKST);
    assert.match(EXECUTE_GEBLOKKEERD_TEKST, /Kopieer eerst de handtekening/);
    assert.match(EXECUTE_GEBLOKKEERD_TEKST, /na herstarten is die weg/);
    assert.notInclude(w.regels.join("\n"), "FOUT bij execute_action");
  });

  it("andere fouten blijven zoals voorheen en blokkeren Execute niet", () => {
    for (const err of [
      { kind: "RpcError", message: "RPC response error -32002: nep" },
      { kind: "TransactieMislukt", message: "Transactie mislukt (status Finalized): nep. Handtekening:\n" + NEP_HANDTEKENING },
      { kind: "ChallengeMismatch" },
      new Error("los"),
    ]) {
      const w = executeFoutWeergave(err);
      assert.isFalse(w.executeBlokkeren);
      assert.lengthOf(w.regels, 1);
      assert.match(w.regels[0], /^FOUT bij execute_action: /);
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
      const w = executeFoutWeergave(err);
      assert.isFalse(w.executeBlokkeren);
      assert.lengthOf(w.regels, 1);
    }
  });
});
