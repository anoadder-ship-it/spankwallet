import { assert } from "chai";
import * as fs from "fs";
import * as path from "path";
import { JSDOM } from "jsdom";
import { EXECUTE_GEBLOKKEERD_TEKST, EXECUTE_KAART_OPEN_TEKST, EXECUTE_LOOPT_TEKST } from "../../desktop/src/executeFout";

/**
 * STATUS.md sectie 206: desktop/src/main.ts met de echte desktop/index.html en
 * een nep-invoke. Er loopt nooit meer dan één uitvoering, en een
 * bevestigingskaart die al openstond, komt niet om de blokkade heen. Sinds §209
 * is er ook nooit meer dan één Execute-kaart. Sinds §207
 * komt de blokkade van Rust (openstaande_transactie). Nepdata, geen echte
 * transactie.
 */
const NEP_HANDTEKENING =
  "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU";

describe("main.ts (desktop): één uitvoering tegelijk, ook met open kaarten (§206)", () => {
  const g = global as any;
  const NAMEN = ["document", "window"] as const;
  const bewaard: Record<string, unknown> = {};
  const bewaardeFout = console.error;
  let doc: Document;
  let aanroepen: string[];
  let stand: unknown;
  let statuscontrole: () => Promise<unknown>;
  let lopend: { klaar: (v: unknown) => void; mislukt: (e: unknown) => void }[];

  const rust = async () => {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
  };
  const el = <T extends HTMLElement>(id: string) => doc.getElementById(id) as T;
  const executeKnop = () => el<HTMLButtonElement>("execute-btn");
  const uitvoer = () => el("output").textContent!;
  const aantal = (cmd: string) => aanroepen.filter((c) => c === cmd).length;
  // Opent een ingevulde kaart en geeft de bevestigknop.
  const openKaart = async () => {
    executeKnop().click();
    await rust();
    el<HTMLInputElement>("preview-input-amount").value = "0,001";
    el<HTMLInputElement>("preview-input-recipient").value = "11111111111111111111111111111111";
    return el<HTMLButtonElement>("preview-confirm-btn");
  };

  before(() => {
    for (const n of NAMEN) bewaard[n] = g[n];
  });
  after(() => {
    for (const n of NAMEN) g[n] = bewaard[n];
    console.error = bewaardeFout;
  });

  beforeEach(async () => {
    aanroepen = [];
    stand = { soort: "geen" };
    lopend = [];
    console.error = () => {};
    const html = fs
      .readFileSync(path.join(process.cwd(), "desktop", "index.html"), "utf8")
      .replace(/<script[^>]*><\/script>/, "")
      .replace(/<link[^>]*>/, "");
    const dom = new JSDOM(html, { url: "http://tauri.localhost/" });
    const w = dom.window as any;
    doc = w.document;
    w.prompt = () => "0000";
    w.__TAURI_INTERNALS__ = {
      invoke: (cmd: string) => {
        aanroepen.push(cmd);
        switch (cmd) {
          case "fee_payer_exists":
            return Promise.resolve(true);
          case "unlock_fee_payer":
            return Promise.resolve({ pubkeyBase58: "NepBetaler" });
          case "laatste_betaling":
            return Promise.resolve({ soort: "geen" });
          case "controleer_openstaande_transactie":
            return statuscontrole();
          case "openstaande_transactie":
            return Promise.resolve(stand);
          case "register_passkey":
            return Promise.resolve({ compressedPublicKeyB64url: "AgIC", credentialIdB64url: "AAAA" });
          case "prepare_execute_challenge":
            return Promise.resolve({ challengeB64url: "AAAA", actionNonce: 1 });
          case "sign_with_passkey":
            return Promise.resolve({ clientDataJsonB64url: "AA", authenticatorDataB64url: "AA", signatureDerB64url: "AA" });
          case "execute_action":
            return new Promise((klaar, mislukt) => lopend.push({ klaar, mislukt }));
          default:
            return Promise.reject(new Error(`onverwachte invoke ${cmd}`));
        }
      },
    };
    g.window = w;
    g.document = doc;
    // Verse module per test: main.ts houdt zijn toestand op moduleniveau.
    const pad = require.resolve("../../desktop/src/main");
    delete require.cache[pad];
    require(pad);
    w.dispatchEvent(new w.Event("DOMContentLoaded"));
    await rust();
    el<HTMLInputElement>("preview-input-password").value = "geheim";
    el("preview-confirm-btn").click();
    el("register-passkey-btn").click();
    await rust();
    el<HTMLInputElement>("wallet-pda-input").value = "11111111111111111111111111111111";
  });

  it("Execute staat uit zolang een uitvoering loopt, ook na opnieuw registreren, en gaat daarna weer aan", async () => {
    assert.isFalse(executeKnop().disabled, "aan na registratie");
    (await openKaart()).click();
    await rust();
    assert.strictEqual(aantal("execute_action"), 1);
    assert.isTrue(executeKnop().disabled, "uit tijdens de uitvoering");
    el("register-passkey-btn").click();
    await rust();
    assert.isTrue(executeKnop().disabled, "registreren zet hem niet aan");

    lopend[0].klaar({ signature: NEP_HANDTEKENING });
    await rust();
    assert.isFalse(executeKnop().disabled, "weer aan na succes");

    (await openKaart()).click();
    await rust();
    lopend[1].mislukt({ kind: "RpcError", message: "nep" });
    await rust();
    assert.isFalse(executeKnop().disabled, "weer aan na een gewone fout");
    assert.strictEqual(aantal("execute_action"), 2);
  });

  it("met een open kaart komt er geen tweede, ook niet als de knop toch aan zou staan", async () => {
    const eerste = await openKaart();
    assert.isTrue(executeKnop().disabled, "uit zolang de kaart open staat");
    executeKnop().disabled = false;
    executeKnop().click();
    await rust();
    assert.include(uitvoer(), EXECUTE_KAART_OPEN_TEKST);
    assert.strictEqual(el("preview-confirm-btn"), eerste, "de eerste kaart staat er nog");
    assert.strictEqual(el<HTMLInputElement>("preview-input-amount").value, "0,001", "en is nog ingevuld");
    eerste.click();
    await rust();
    assert.strictEqual(aantal("execute_action"), 1);
  });

  it("na weigeren van de kaart gaat Execute weer aan", async () => {
    await openKaart();
    el("preview-deny-btn").click();
    await rust();
    assert.isFalse(executeKnop().disabled);
    assert.strictEqual(aantal("prepare_execute_challenge"), 0);
  });

  it("een kaart die bevestigd wordt tijdens een statuscontrole, doet niets", async () => {
    statuscontrole = () => new Promise(() => {});
    const kaart = await openKaart();
    el("openstaand-status-btn").click();
    kaart.click();
    await rust();
    assert.strictEqual(aantal("controleer_openstaande_transactie"), 1);
    assert.strictEqual(aantal("prepare_execute_challenge"), 0);
    assert.include(uitvoer(), EXECUTE_LOOPT_TEKST);
  });

  it("raakt Execute geblokkeerd terwijl de kaart open staat, dan doet de kaart niets", async () => {
    const kaart = await openKaart();
    stand = { soort: "openstaand", handtekening: NEP_HANDTEKENING, wallet: "nep", tijdstip: 1 };
    statuscontrole = async () => ({ uitkomst: "onbekend", melding: "nep" });
    el("openstaand-status-btn").click();
    await rust();
    kaart.click();
    await rust();
    assert.strictEqual(aantal("prepare_execute_challenge"), 0);
    assert.include(uitvoer(), EXECUTE_GEBLOKKEERD_TEKST);
    assert.isTrue(executeKnop().disabled);
  });

  it("na 'bevestiging onbekend' staat de handtekening in de uitvoer en heft registreren de blokkade niet op", async () => {
    (await openKaart()).click();
    await rust();
    stand = { soort: "openstaand", handtekening: NEP_HANDTEKENING, wallet: "nep", tijdstip: 1 };
    lopend[0].mislukt({ kind: "BevestigingOnbekend", message: `Bevestiging onbekend:\n${NEP_HANDTEKENING}\n(reden: nep)` });
    await rust();
    assert.isTrue(executeKnop().disabled);
    assert.include(uitvoer().split("\n"), NEP_HANDTEKENING);
    el("register-passkey-btn").click();
    await rust();
    assert.isTrue(executeKnop().disabled, "registreren heft de blokkade niet op");
  });
});
