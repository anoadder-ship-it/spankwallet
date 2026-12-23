import { assert } from "chai";
import * as fs from "fs";
import * as path from "path";
import { JSDOM } from "jsdom";
import { EXECUTE_GEBLOKKEERD_TEKST, EXECUTE_LOOPT_TEKST, EXECUTE_STAND_ONBEKEND_TEKST } from "../../desktop/src/executeFout";

/**
 * STATUS.md sectie 207: de openstaande transactie in de interface, met de echte
 * desktop/src/main.ts en desktop/index.html in jsdom. De nep-invoke speelt Rust:
 * `stand` is wat er "op schijf" staat en overleeft een herladen pagina. Dat Rust
 * zelf weigert en de overgetypte tekens controleert, testen de Rust-tests.
 */
const NEP_HANDTEKENING =
  "2hxGyn4y9Mjkii76BqmxVoNYbTs3tw97bmtZRXnDoZPAw7VZTWhhk1aV11DtFgYGVibPaty4PQLHVLaKrT24NxGU";
const OPEN = { soort: "openstaand", handtekening: NEP_HANDTEKENING, wallet: "NepWallet111", tijdstip: 1_766_400_000 };
const GEEN = { soort: "geen" };

describe("main.ts (desktop): openstaande transactie (§207)", () => {
  const g = global as any;
  const NAMEN = ["document", "window"] as const;
  const bewaard: Record<string, unknown> = {};
  const bewaardeFout = console.error;
  let doc: Document;
  let aanroepen: { cmd: string; args: any }[];
  let stand: unknown;
  let antwoorden: Record<string, (args: any) => unknown>;

  const rust = async () => {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
  };
  const el = <T extends HTMLElement>(id: string) => doc.getElementById(id) as T;
  const knop = (id: string) => el<HTMLButtonElement>(id);
  const uitvoer = () => el("output").textContent!;
  const aantal = (cmd: string) => aanroepen.filter((a) => a.cmd === cmd).length;

  const lees = (...delen: string[]) => fs.readFileSync(path.join(process.cwd(), "desktop", ...delen), "utf8");
  // De echte pagina met de echte stylesheet, zonder script.
  const pagina = () =>
    lees("index.html")
      .replace(/<script[^>]*><\/script>/, "")
      .replace(/<link[^>]*>/, () => `<style>${lees("src", "styles.css")}</style>`);
  // Het element met alles eromheen, en de berekende stijl.
  const metOuders = (id: string) => {
    const lijst: { e: HTMLElement; stijl: CSSStyleDeclaration }[] = [];
    for (let e: HTMLElement | null = el(id); e; e = e.parentElement)
      lijst.push({ e, stijl: doc.defaultView!.getComputedStyle(e) });
    return lijst;
  };
  const zichtbaar = (id: string) =>
    metOuders(id).every(
      ({ e, stijl }) => !e.hidden && stijl.display !== "none" && stijl.visibility !== "hidden" && stijl.opacity !== "0"
    );

  // Laadt de pagina opnieuw: verse module, zelfde `stand`.
  const laad = async (registreer = true) => {
    const html = pagina();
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
    el<HTMLInputElement>("preview-input-password").value = "geheim";
    knop("preview-confirm-btn").click();
    if (registreer) knop("register-passkey-btn").click();
    await rust();
    el<HTMLInputElement>("wallet-pda-input").value = "11111111111111111111111111111111";
  };
  const voerUit = async () => {
    knop("execute-btn").click();
    await rust();
    el<HTMLInputElement>("preview-input-amount").value = "0,001";
    el<HTMLInputElement>("preview-input-recipient").value = "11111111111111111111111111111111";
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
    stand = GEEN;
    antwoorden = {
      fee_payer_exists: () => true,
      unlock_fee_payer: () => ({ pubkeyBase58: "NepBetaler" }),
      laatste_betaling: () => GEEN,
      register_passkey: () => ({ compressedPublicKeyB64url: "AgIC", credentialIdB64url: "AAAA" }),
      prepare_execute_challenge: () => ({ challengeB64url: "AAAA", actionNonce: 1 }),
      sign_with_passkey: () => ({ clientDataJsonB64url: "AA", authenticatorDataB64url: "AA", signatureDerB64url: "AA" }),
      openstaande_transactie: () => stand,
    };
  });

  it("index.html zonder script: Execute uit, paneel en vrijgave verborgen, invoerveld leeg", () => {
    doc = new JSDOM(pagina()).window.document;
    assert.isTrue(knop("execute-btn").disabled);
    assert.isTrue(el("openstaand").hidden);
    assert.isTrue(el("openstaand-vrijgeven").hidden);
    assert.strictEqual(el<HTMLInputElement>("openstaand-invoer").value, "");
  });

  it("de handtekening is te selecteren en te kopiëren", async () => {
    stand = OPEN;
    await laad();
    assert.isTrue(zichtbaar("openstaand-handtekening"));
    assert.strictEqual(el("openstaand-handtekening").tagName, "PRE");
    for (const { e, stijl } of metOuders("openstaand-handtekening")) {
      for (const eigenschap of ["user-select", "-webkit-user-select"])
        assert.notInclude(["none", "all"], stijl.getPropertyValue(eigenschap), `${eigenschap} op ${e.tagName}#${e.id}`);
      assert.notStrictEqual(stijl.getPropertyValue("pointer-events"), "none", `${e.tagName}#${e.id}`);
      assert.isFalse(e.hasAttribute("inert"), `${e.tagName}#${e.id}`);
      assert.isFalse(e.hasAttribute("onselectstart"), `${e.tagName}#${e.id}`);
    }
  });

  it("wallet en datum van de openstaande transactie staan in het paneel", async () => {
    stand = OPEN;
    await laad();
    assert.isTrue(zichtbaar("openstaand-tekst"));
    assert.include(el("openstaand-tekst").textContent!, "NepWallet111");
    // 1.766.400.000 s is 22 december 2025, 10:40 UTC.
    assert.include(el("openstaand-tekst").textContent!, "22-12-2025");
  });

  it("de statusknop is zichtbaar en bruikbaar bij elke stand behalve 'geen'", async () => {
    for (const s of [OPEN, { soort: "onleesbaar", reden: "nep" }, { soort: "anders" }]) {
      stand = s;
      await laad();
      assert.isTrue(zichtbaar("openstaand-status-btn"), s.soort);
      assert.isFalse(knop("openstaand-status-btn").disabled, s.soort);
      assert.strictEqual(knop("openstaand-status-btn").textContent, "Status controleren");
    }
  });

  it("de app vult het invoerveld nooit zelf in", async () => {
    const leeg = (wanneer: string) => {
      const invoer = el<HTMLInputElement>("openstaand-invoer");
      assert.deepEqual([invoer.value, invoer.defaultValue, invoer.placeholder], ["", "", ""], wanneer);
    };
    antwoorden.geef_openstaande_transactie_vrij = () => {
      throw { kind: "Geblokkeerd", message: "Niet vrijgegeven: nep" };
    };
    antwoorden.controleer_openstaande_transactie = () => ({ uitkomst: "onbekend", melding: "nep" });
    for (const s of [OPEN, { soort: "onleesbaar", reden: "nep" }]) {
      stand = s;
      await laad();
      leeg("na het laden");
      el("openstaand-invoer").focus();
      el("openstaand-invoer").click();
      leeg("na focus en klik");
      knop("openstaand-status-btn").click();
      await rust();
      leeg("na een statuscontrole");
      knop("openstaand-vrijgeven-btn").click();
      leeg("direct na vrijgeven");
      await rust();
      leeg("na een geweigerde vrijgave");
    }
    // Zonder te typen gaat er niets anders dan een lege tekst naar Rust.
    assert.deepEqual(
      aanroepen.filter((a) => a.cmd === "geef_openstaande_transactie_vrij").map((a) => a.args),
      [{ bevestiging: "" }, { bevestiging: "" }]
    );
  });

  it("zonder openstaande transactie: geen paneel, Execute aan na registratie", async () => {
    await laad();
    assert.isTrue(el("openstaand").hidden);
    assert.isFalse(knop("execute-btn").disabled);
  });

  it("bij het starten: volledige handtekening zichtbaar en Execute uit, ook na registreren", async () => {
    stand = OPEN;
    await laad();
    assert.isFalse(el("openstaand").hidden);
    assert.strictEqual(el("openstaand-handtekening").textContent, NEP_HANDTEKENING);
    assert.isTrue(knop("execute-btn").disabled);
    assert.isFalse(el("openstaand-vrijgeven").hidden);
    assert.match(el("openstaand-waarschuwing").textContent!, /explorer.*dubbel.*eerste 8 tekens/s);
  });

  it("na BevestigingOnbekend en herladen blijft het geblokkeerd", async () => {
    antwoorden.execute_action = () => {
      stand = OPEN;
      throw { kind: "BevestigingOnbekend", message: `nep\n${NEP_HANDTEKENING}` };
    };
    await laad();
    await voerUit();
    for (const herladen of [false, true]) {
      if (herladen) await laad();
      assert.isTrue(knop("execute-btn").disabled);
      assert.strictEqual(el("openstaand-handtekening").textContent, NEP_HANDTEKENING);
    }
    assert.strictEqual(aantal("execute_action"), 1);
  });

  it("tussen het einde van een uitvoering en het antwoord van Rust blijft Execute uit", async () => {
    antwoorden.execute_action = () => {
      throw { kind: "BevestigingOnbekend", message: "nep" };
    };
    await laad();
    let klaar!: (v: unknown) => void;
    antwoorden.openstaande_transactie = () => new Promise((r) => (klaar = r));
    await voerUit();
    assert.strictEqual(aantal("execute_action"), 1);
    assert.isTrue(knop("execute-btn").disabled, "stand nog niet bekend");
    // Het slot zelf, niet alleen de knop: registreren werkt de knop bij met de
    // oude stand ("geen"), en een klik mag niets starten.
    knop("register-passkey-btn").click();
    await rust();
    assert.isTrue(knop("execute-btn").disabled, "registreren zet hem niet aan");
    knop("execute-btn").disabled = false;
    knop("execute-btn").click();
    knop("openstaand-status-btn").disabled = false;
    knop("openstaand-status-btn").click();
    await rust();
    assert.include(uitvoer(), EXECUTE_LOOPT_TEKST);
    assert.isNull(doc.getElementById("preview-confirm-btn"), "geen nieuwe kaart");
    assert.strictEqual(aantal("controleer_openstaande_transactie"), 0);
    klaar(OPEN);
    await rust();
    assert.isTrue(knop("execute-btn").disabled);
    assert.isFalse(el("openstaand").hidden);
  });

  it("ook na succes telt de stand van Rust (record niet te wissen)", async () => {
    antwoorden.execute_action = () => {
      stand = OPEN;
      return { signature: NEP_HANDTEKENING };
    };
    await laad();
    await voerUit();
    assert.include(uitvoer(), "SUCCES");
    assert.isTrue(knop("execute-btn").disabled);
    assert.isFalse(el("openstaand").hidden);
  });

  it("zolang Rust nog niet antwoordde, of iets onbegrijpelijks of een fout geeft: Execute uit", async () => {
    const gevallen: (() => unknown)[] = [
      () => new Promise(() => {}),
      () => null,
      () => ({ soort: "anders" }),
      () => {
        throw { kind: "OpslagFout", message: "nepfout" };
      },
    ];
    for (const antwoord of gevallen) {
      antwoorden.openstaande_transactie = antwoord;
      await laad();
      assert.isTrue(knop("execute-btn").disabled);
      knop("execute-btn").disabled = false;
      knop("execute-btn").click();
      await rust();
      assert.include(uitvoer(), EXECUTE_STAND_ONBEKEND_TEKST);
      assert.notInclude(uitvoer(), "er staat een transactie open");
    }
    assert.isFalse(el("openstaand").hidden);
    assert.include(el("openstaand-tekst").textContent!, "nepfout");
    assert.isTrue(el("openstaand-vrijgeven").hidden, "niets om vrij te geven");
    assert.strictEqual(aantal("prepare_execute_challenge"), 0);
  });

  it("met een echte openstaande transactie zegt de weigering dat ook", async () => {
    for (const s of [OPEN, { soort: "onleesbaar", reden: "nep" }]) {
      stand = s;
      await laad();
      knop("execute-btn").disabled = false;
      knop("execute-btn").click();
      await rust();
      assert.include(uitvoer(), EXECUTE_GEBLOKKEERD_TEKST);
      assert.notInclude(uitvoer(), EXECUTE_STAND_ONBEKEND_TEKST);
    }
  });

  it("na een statuscontrole blijft alles op slot tot Rust de nieuwe stand gaf", async () => {
    stand = OPEN;
    await laad();
    antwoorden.controleer_openstaande_transactie = () => ({ uitkomst: "nietUitgevoerd", melding: "nep" });
    let klaar!: (v: unknown) => void;
    antwoorden.openstaande_transactie = () => new Promise((r) => (klaar = r));
    knop("openstaand-status-btn").click();
    await rust();
    for (const id of ["execute-btn", "openstaand-status-btn", "openstaand-vrijgeven-btn"]) {
      assert.isTrue(knop(id).disabled, id);
      knop(id).disabled = false;
      knop(id).click();
    }
    await rust();
    assert.strictEqual(aantal("controleer_openstaande_transactie"), 1);
    assert.strictEqual(aantal("geef_openstaande_transactie_vrij"), 0);
    klaar(GEEN);
    await rust();
    assert.isFalse(knop("execute-btn").disabled);
  });

  it("status controleren: melding getoond; Execute pas aan als Rust 'geen' zegt", async () => {
    stand = OPEN;
    await laad();
    antwoorden.controleer_openstaande_transactie = () => ({ uitkomst: "onbekend", melding: "Nog geen uitsluitsel: nep" });
    knop("openstaand-status-btn").click();
    await rust();
    assert.include(uitvoer(), "Nog geen uitsluitsel: nep");
    assert.isTrue(knop("execute-btn").disabled);

    antwoorden.controleer_openstaande_transactie = () => {
      throw { kind: "RpcError", message: "nep-rpc" };
    };
    knop("openstaand-status-btn").click();
    await rust();
    assert.include(uitvoer(), "Statuscontrole mislukt: nep-rpc");
    assert.isTrue(knop("execute-btn").disabled);

    antwoorden.controleer_openstaande_transactie = () => {
      stand = GEEN;
      return { uitkomst: "nietUitgevoerd", melding: "Niet uitgevoerd: nep" };
    };
    knop("openstaand-status-btn").click();
    await rust();
    assert.include(uitvoer(), "Niet uitgevoerd: nep");
    assert.isTrue(el("openstaand").hidden);
    assert.isFalse(knop("execute-btn").disabled);
  });

  it("tijdens een statuscontrole staan alle knoppen uit en loopt er één", async () => {
    stand = OPEN;
    await laad();
    let klaar!: (v: unknown) => void;
    antwoorden.controleer_openstaande_transactie = () => new Promise((r) => (klaar = r));
    knop("openstaand-status-btn").click();
    await rust();
    for (const id of ["execute-btn", "openstaand-status-btn", "openstaand-vrijgeven-btn"]) {
      assert.isTrue(knop(id).disabled, id);
      knop(id).disabled = false;
      knop(id).click();
    }
    await rust();
    assert.strictEqual(aantal("controleer_openstaande_transactie"), 1);
    assert.strictEqual(aantal("geef_openstaande_transactie_vrij"), 0);
    klaar({ uitkomst: "onbekend", melding: "nep" });
    await rust();
    assert.isFalse(knop("openstaand-status-btn").disabled);
  });

  it("vrijgeven: stuurt precies het overgetypte door; Rust beslist", async () => {
    stand = OPEN;
    antwoorden.geef_openstaande_transactie_vrij = ({ bevestiging }) => {
      if (bevestiging !== NEP_HANDTEKENING.slice(0, 8)) throw { kind: "Geblokkeerd", message: "Niet vrijgegeven: nep" };
      stand = GEEN;
      return null;
    };
    await laad();
    const typ = async (tekst: string) => {
      el<HTMLInputElement>("openstaand-invoer").value = tekst;
      knop("openstaand-vrijgeven-btn").click();
      await rust();
    };
    await typ("fout");
    assert.include(uitvoer(), "Vrijgeven mislukt: Niet vrijgegeven: nep");
    assert.isTrue(knop("execute-btn").disabled);
    assert.strictEqual(el<HTMLInputElement>("openstaand-invoer").value, "", "opnieuw typen");

    await typ(` ${NEP_HANDTEKENING.slice(0, 8)} `);
    assert.deepEqual(
      aanroepen.filter((a) => a.cmd === "geef_openstaande_transactie_vrij").map((a) => a.args),
      [{ bevestiging: "fout" }, { bevestiging: NEP_HANDTEKENING.slice(0, 8) }]
    );
    assert.isTrue(el("openstaand").hidden);
    assert.isFalse(knop("execute-btn").disabled);
  });

  it("onleesbaar record: reden als tekst (geen HTML), vraagt om het woord VRIJGEVEN", async () => {
    stand = { soort: "onleesbaar", reden: "<img src=x id=ingespoten>" };
    await laad();
    assert.isTrue(knop("execute-btn").disabled);
    assert.include(el("openstaand-tekst").textContent!, "<img src=x");
    assert.isNull(doc.getElementById("ingespoten"));
    assert.isFalse(el("openstaand-vrijgeven").hidden);
    assert.match(el("openstaand-waarschuwing").textContent!, /explorer.*woord VRIJGEVEN/s);
    assert.strictEqual(el("openstaand-handtekening").textContent, "");
  });
});
