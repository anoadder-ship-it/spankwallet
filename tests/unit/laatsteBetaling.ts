import { assert } from "chai";
import * as fs from "fs";
import * as path from "path";
import { JSDOM } from "jsdom";
import { EXECUTE_FEE_PAYER_TEKST } from "../../desktop/src/executeFout";
import { lamportsAlsSol } from "../../desktop/src/laatsteBetaling";
import { hasAdditionalPasskey } from "../../client/src/passkeys";

/**
 * STATUS.md sectie 209, met de echte desktop/src/main.ts, desktop/index.html en
 * styles.css in jsdom en een nep-invoke: het blok "Laatste bevestigde betaling",
 * Execute pas na de fee-payer, uitgeschakelde knoppen en de lege Execute-kaart.
 * Dat Rust de betaling op schijf zet vóór het record verdwijnt, testen de
 * Rust-tests. Nepdata, geen echte transactie.
 */
const NEP_HANDTEKENING =
  "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU";
const GEEN = { soort: "geen" };
const BETALING = {
  soort: "betaling",
  handtekening: NEP_HANDTEKENING,
  wallet: "NepWallet111",
  ontvanger: "NepOntvanger222",
  bedragLamports: "1500000",
  tijdstip: 1_766_400_000,
};
const ADRES = "11111111111111111111111111111111";

describe("main.ts (desktop): laatste betaling, fee-payer eerst en lege kaart (§209)", () => {
  const g = global as any;
  const NAMEN = ["document", "window"] as const;
  const bewaard: Record<string, unknown> = {};
  const bewaardeFout = console.error;
  let doc: Document;
  let aanroepen: { cmd: string; args: any }[];
  let antwoorden: Record<string, (args: any) => unknown>;

  const rust = async () => {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
  };
  const el = <T extends HTMLElement>(id: string) => doc.getElementById(id) as T;
  const knop = (id: string) => el<HTMLButtonElement>(id);
  const uitvoer = () => el("output").textContent!;
  const aantal = (cmd: string) => aanroepen.filter((a) => a.cmd === cmd).length;
  const kaart = () => doc.querySelector(".preview-eyebrow")?.textContent ?? null;
  const vul = (id: string, waarde: string) => (el<HTMLInputElement>(`preview-input-${id}`).value = waarde);
  const lees = (...delen: string[]) => fs.readFileSync(path.join(process.cwd(), "desktop", ...delen), "utf8");

  const laad = async () => {
    const html = lees("index.html")
      .replace(/<script[^>]*><\/script>/, "")
      .replace(/<link[^>]*>/, () => `<style>${lees("src", "styles.css")}</style>`);
    const w = new JSDOM(html, { url: "http://tauri.localhost/" }).window as any;
    doc = w.document;
    w.prompt = () => "0000";
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args: any) => {
        aanroepen.push({ cmd, args });
        if (!antwoorden[cmd]) throw new Error(`onverwachte invoke ${cmd}`);
        return antwoorden[cmd](args);
      },
    };
    g.window = w;
    g.document = doc;
    const pad = require.resolve("../../desktop/src/main");
    delete require.cache[pad];
    require(pad);
    w.dispatchEvent(new w.Event("DOMContentLoaded"));
    await rust();
  };
  const ontgrendel = async () => {
    vul("password", "geheim");
    knop("preview-confirm-btn").click();
    await rust();
  };
  const registreer = async () => {
    knop("register-passkey-btn").click();
    await rust();
    el<HTMLInputElement>("wallet-pda-input").value = ADRES;
  };
  const start = async () => {
    await laad();
    await ontgrendel();
    await registreer();
  };
  const voerUit = async () => {
    knop("execute-btn").click();
    await rust();
    vul("amount", "0,001");
    vul("recipient", ADRES);
    knop("preview-confirm-btn").click();
    await rust();
  };

  before(() => {
    for (const n of NAMEN) bewaard[n] = g[n];
  });
  after(() => {
    for (const n of NAMEN) g[n] = bewaard[n];
    console.error = bewaardeFout;
  });
  beforeEach(() => {
    console.error = () => {};
    aanroepen = [];
    antwoorden = {
      fee_payer_exists: () => true,
      unlock_fee_payer: () => ({ pubkeyBase58: "NepBetaler" }),
      register_passkey: () => ({ compressedPublicKeyB64url: "AgIC", credentialIdB64url: "AAAA" }),
      prepare_execute_challenge: () => ({ challengeB64url: "AAAA", actionNonce: 1 }),
      sign_with_passkey: () => ({ clientDataJsonB64url: "AA", authenticatorDataB64url: "AA", signatureDerB64url: "AA" }),
      execute_action: () => ({ signature: NEP_HANDTEKENING }),
      openstaande_transactie: () => GEEN,
      controleer_openstaande_transactie: () => ({ uitkomst: "bevestigd", melding: "nep" }),
      laatste_betaling: () => GEEN,
    };
  });

  const gegevens = () =>
    ["datum", "bedrag", "ontvanger", "wallet", "handtekening"].map((n) => el(`laatste-${n}`).textContent!);

  it("bij het starten: datum, bedrag, ontvanger, wallet en handtekening, nog voor het ontgrendelen", async () => {
    antwoorden.laatste_betaling = () => BETALING;
    await laad();
    assert.isFalse(el("laatste-betaling").hidden);
    assert.isFalse(el("laatste-gegevens").hidden);
    assert.isTrue(el("laatste-melding").hidden);
    assert.strictEqual(el("laatste-betaling").querySelector("h2")!.textContent, "Laatste bevestigde betaling");
    const [datum, ...rest] = gegevens();
    assert.include(datum, "22-12-2025");
    assert.deepEqual(rest, ["0,0015 SOL", "NepOntvanger222", "NepWallet111", NEP_HANDTEKENING]);
  });

  it("geen betaling: blok verborgen, ook in index.html zelf", async () => {
    assert.match(lees("index.html"), /<section id="laatste-betaling" hidden>/);
    await laad();
    assert.isTrue(el("laatste-betaling").hidden);
  });

  it("betaling uit een record van versie 1: ontvanger en bedrag als niet bewaard", async () => {
    antwoorden.laatste_betaling = () => ({ ...BETALING, ontvanger: null, bedragLamports: null });
    await laad();
    const [, bedrag, ontvanger, wallet] = gegevens();
    assert.match(bedrag, /^niet bewaard/);
    assert.match(ontvanger, /^niet bewaard/);
    assert.strictEqual(wallet, "NepWallet111");
  });

  it("onleesbaar, een fout of een vreemd antwoord: gemeld, en Execute gaat gewoon aan", async () => {
    const gevallen: [() => unknown, string][] = [
      [() => ({ soort: "onleesbaar", reden: "nepreden" }), "nepreden"],
      [
        () => {
          throw { kind: "OpslagFout", message: "nepfout" };
        },
        "nepfout",
      ],
      [() => null, "Onverwacht antwoord"],
      [() => ({ soort: "anders" }), "Onverwacht antwoord"],
    ];
    for (const [antwoord, tekst] of gevallen) {
      antwoorden.laatste_betaling = antwoord;
      await start();
      assert.isFalse(el("laatste-betaling").hidden, tekst);
      assert.isFalse(el("laatste-melding").hidden, tekst);
      assert.include(el("laatste-melding").textContent!, "niet te lezen");
      assert.include(el("laatste-melding").textContent!, tekst);
      assert.isTrue(el("laatste-gegevens").hidden, tekst);
      assert.isFalse(knop("execute-btn").disabled, tekst);
    }
  });

  it("antwoordt Rust hier niet op, dan houdt dat Execute niet op", async () => {
    antwoorden.laatste_betaling = () => new Promise(() => {});
    await start();
    assert.isFalse(knop("execute-btn").disabled);
    await voerUit();
    assert.isFalse(knop("execute-btn").disabled, "ook niet na een uitvoering");
  });

  it("na een uitvoering en na een statuscontrole staat de nieuwe betaling er", async () => {
    antwoorden.execute_action = () => {
      antwoorden.laatste_betaling = () => BETALING;
      return { signature: NEP_HANDTEKENING };
    };
    await start();
    assert.isTrue(el("laatste-betaling").hidden);
    await voerUit();
    assert.isFalse(el("laatste-betaling").hidden);
    assert.strictEqual(el("laatste-handtekening").textContent, NEP_HANDTEKENING);

    antwoorden.controleer_openstaande_transactie = () => {
      antwoorden.laatste_betaling = () => ({ ...BETALING, handtekening: "NaControle" });
      return { uitkomst: "bevestigd", melding: "nep" };
    };
    knop("openstaand-status-btn").click();
    await rust();
    assert.strictEqual(el("laatste-handtekening").textContent, "NaControle");
  });

  it("een laat antwoord van een eerdere vraag vervangt de nieuwe betaling niet", async () => {
    let laat!: (v: unknown) => void;
    antwoorden.laatste_betaling = () => new Promise((r) => (laat = r));
    await start();
    const eerste = laat;
    antwoorden.laatste_betaling = () => BETALING;
    await voerUit();
    eerste(GEEN);
    await rust();
    assert.strictEqual(el("laatste-handtekening").textContent, NEP_HANDTEKENING);
    assert.isFalse(el("laatste-betaling").hidden);
  });

  it("alles als tekst: HTML in een veld wordt geen element", async () => {
    const html = "<img src=x class=ingespoten>";
    antwoorden.laatste_betaling = () => ({ ...BETALING, handtekening: html, wallet: html, ontvanger: html });
    await laad();
    assert.deepEqual(gegevens().slice(2), [html, html, html]);
    antwoorden.laatste_betaling = () => ({ soort: "onleesbaar", reden: html });
    await laad();
    assert.include(el("laatste-melding").textContent!, html);
    assert.isNull(doc.querySelector(".ingespoten"));
  });

  it("lamports naar SOL: exact, ook boven 2^53", () => {
    for (const [lamports, sol] of [
      ["0", "0 SOL"],
      ["1", "0,000000001 SOL"],
      ["1000000", "0,001 SOL"],
      ["1000000000", "1 SOL"],
      ["10500000000", "10,5 SOL"],
      ["18446744073709551615", "18446744073,709551615 SOL"],
    ])
      assert.strictEqual(lamportsAlsSol(lamports), sol);
  });

  it("tot de fee-payer ontgrendeld is: Execute uit, runExecute weigert, de ontgrendelkaart blijft staan", async () => {
    await laad();
    await registreer();
    assert.strictEqual(kaart(), "Ontgrendelen");
    assert.isTrue(knop("execute-btn").disabled);
    knop("execute-btn").disabled = false;
    knop("execute-btn").click();
    await rust();
    assert.include(uitvoer(), EXECUTE_FEE_PAYER_TEKST);
    assert.strictEqual(kaart(), "Ontgrendelen");
    await ontgrendel();
    assert.isFalse(knop("execute-btn").disabled);
  });

  it("een verkeerd wachtwoord zet Execute niet aan", async () => {
    antwoorden.unlock_fee_payer = () => {
      throw { kind: "WrongPasswordOrCorrupt" };
    };
    await laad();
    await registreer();
    await ontgrendel();
    assert.strictEqual(kaart(), "Ontgrendelen mislukt");
    assert.isTrue(knop("execute-btn").disabled);
  });

  it("nieuwe fee-payer: Execute pas aan na de laatste kaart; mislukt het aanmaken, dan blijft het uit", async () => {
    antwoorden.fee_payer_exists = () => false;
    antwoorden.setup_fee_payer = () => ({ pubkeyBase58: "NepBetaler" });
    const maakAan = async () => {
      await laad();
      await registreer();
      assert.isTrue(knop("execute-btn").disabled);
      vul("password", "geheim123");
      vul("passwordConfirm", "geheim123");
      knop("preview-confirm-btn").click();
      await rust();
      assert.isTrue(knop("execute-btn").disabled);
    };
    await maakAan();
    assert.strictEqual(kaart(), "Fee-payer aangemaakt");
    knop("preview-deny-btn").click();
    await rust();
    assert.isFalse(knop("execute-btn").disabled);

    antwoorden.setup_fee_payer = () => {
      throw { kind: "Io", message: "nep" };
    };
    await maakAan();
    assert.include(uitvoer(), "FOUT bij fee-payer-bootstrap");
  });

  it("een uitgeschakelde knop ziet er anders uit dan een ingeschakelde", async () => {
    await start();
    const stijl = () => {
      const s = doc.defaultView!.getComputedStyle(knop("execute-btn"));
      return { opacity: s.opacity, cursor: s.cursor };
    };
    assert.strictEqual(stijl().cursor, "pointer");
    knop("execute-btn").disabled = true;
    assert.deepEqual(stijl(), { opacity: "0.45", cursor: "not-allowed" });
  });

  it("de Execute-kaart begint leeg en weigert leeg met een duidelijke fout", async () => {
    await start();
    knop("execute-btn").click();
    await rust();
    const bevestig = async () => {
      knop("preview-confirm-btn").click();
      await rust();
      return el("preview-error")?.textContent;
    };
    for (const id of ["amount", "recipient"]) {
      const invoer = el<HTMLInputElement>(`preview-input-${id}`);
      assert.deepEqual([invoer.value, invoer.defaultValue], ["", ""], id);
    }
    assert.strictEqual(await bevestig(), "Vul een bedrag in.");
    vul("amount", " ");
    vul("recipient", ADRES);
    assert.strictEqual(await bevestig(), "Vul een bedrag in.");
    vul("amount", "0,002");
    vul("recipient", " ");
    assert.strictEqual(await bevestig(), "Vul het adres van de ontvanger in.");
    assert.strictEqual(aantal("prepare_execute_challenge"), 0);
    vul("recipient", ADRES);
    await bevestig();
    assert.deepEqual(aanroepen.filter((a) => a.cmd === "prepare_execute_challenge").map((a) => a.args), [
      { walletPda: ADRES, recipient: ADRES, amountLamports: 2_000_000 },
    ]);
  });
});

describe("client stap 12: de nieuwe sleutel staat tussen de extra sleutels (§209)", () => {
  const sleutel = (n: number) => new Uint8Array(33).fill(n);
  const account = (...sleutels: Uint8Array[]) => ({
    ownerPasskeyRevoked: false,
    count: sleutels.length,
    additionalPasskeys: sleutels,
  });

  it("slaagt op elke plek, faalt als hij ontbreekt", () => {
    assert.isTrue(hasAdditionalPasskey(account(sleutel(1)), sleutel(1)));
    assert.isTrue(hasAdditionalPasskey(account(sleutel(2), sleutel(3), sleutel(1)), sleutel(1)));
    assert.isFalse(hasAdditionalPasskey(account(), sleutel(1)));
    assert.isFalse(hasAdditionalPasskey(account(sleutel(2), sleutel(3)), sleutel(1)));
    const bijna = sleutel(1);
    bijna[32] = 9;
    assert.isFalse(hasAdditionalPasskey(account(bijna), sleutel(1)));
    assert.isFalse(hasAdditionalPasskey(account(new Uint8Array(0)), sleutel(1)));
  });

  it("client/src/main.ts gebruikt deze controle in stap 12 en eist geen aantal meer", () => {
    const bron = fs.readFileSync(path.join(process.cwd(), "client", "src", "main.ts"), "utf8");
    const stap = bron.slice(bron.indexOf("async function runStep12("), bron.indexOf("async function runStep13("));
    assert.include(stap, "if (!hasAdditionalPasskey(passkeys, newPasskeyBytes)) {");
    assert.notMatch(stap, /passkeys\.count\s*[!=]==/);
  });
});
