// Живая проверка вкладки «Организация» раздела «Люди» в окне разработки через CDP
// (окно запущено с WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222):
//   node org-win1.mjs <status|wait <что:секунд>|open|person|keys|filter|search|toggle|list <small|back>|folder|shot <файл.png>|close>
// Печатаются только счётчики, размеры и признаки: ни имён, ни адресов, ни должностей.
import { writeFileSync } from "node:fs";

const [phase, arg] = process.argv.slice(2);
const out = (label, obj) => console.log(label, JSON.stringify(obj));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const page = (await (await fetch("http://127.0.0.1:9222/json")).json()).find((t) => t.type === "page" && /localhost:\d+|tauri\.localhost/.test(t.url) && !t.url.includes("view="));
if (!page) { console.log("нет главного окна"); process.exit(1); }
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((res) => (ws.onopen = res));
let seq = 0;
const pending = new Map();
const errors = [];
ws.onmessage = (ev) => {
  const m = JSON.parse(ev.data);
  if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); return; }
  if (m.method === "Runtime.exceptionThrown") errors.push(String(m.params?.exceptionDetails?.exception?.description ?? "").slice(0, 160));
};
const cdp = (method, params) => new Promise((res) => { const id = ++seq; pending.set(id, res); ws.send(JSON.stringify({ id, method, params })); });
await cdp("Runtime.enable", {});
const PRELUDE = `
  const wait = (ms) => new Promise((r) => setTimeout(r, ms));
  const until = async (fn, ms = 8000) => { const t = Date.now(); while (Date.now() - t < ms) { const v = await fn(); if (v) return v; await wait(120); } return null; };
  const center = (el) => { if (!el) return null; el.scrollIntoView({ block: 'nearest' }); const r = el.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; };
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const people = () => document.querySelector('.people-section div.people');
  const tabBtn = (name) => [...document.querySelectorAll('[role=tab]')].find((b) => b.textContent.trim() === name);
  const rows = () => [...(people()?.querySelectorAll('.list .row') ?? [])];
  const digits = (s) => (s ?? '').replace(/[^0-9]+/g, ' ').trim();
  const status = async () => {
    const s = await invoke('org_status');
    const cur = s.lists.find((l) => l.id === s.list_id);
    return { enabled: s.enabled, lists: s.lists.length, listsWithTotal: s.lists.filter((l) => l.total != null).length, group: cur?.group ?? null, people: s.people, withPhoto: s.with_photo, noPhoto: s.no_photo,
      pending: s.pending, total: s.total, listing: s.listing, listed: s.listed_at != null, activity: s.activity, resting: s.rest_until_ms != null, catalog: s.catalog_at != null };
  };
  const view = () => {
    const p = people();
    const r = rows();
    const sel = p?.querySelector('.org-select');
    return { tabOn: !!tabBtn('Организация')?.classList.contains('on'), rows: r.length, thumbs: r.filter((x) => x.querySelector('img')).length, withLine: r.filter((x) => (x.querySelector('.line')?.textContent ?? '').trim()).length,
      options: sel?.options.length ?? 0, optionsWithNumber: [...(sel?.options ?? [])].filter((o) => /· [0-9]/.test(o.textContent)).length, summaryNumbers: digits(p?.querySelector('.summary')?.textContent),
      summaryLen: (p?.querySelector('.summary')?.textContent ?? '').trim().length, error: !!p?.querySelector('.summary .error'), foot: !!p?.querySelector('.org-foot'), selected: !!p?.querySelector('.list .row.on') };
  };
`;
const run = async (body) => {
  const r = await cdp("Runtime.evaluate", { expression: `(async () => { ${PRELUDE} ${body} })()`, awaitPromise: true, returnByValue: true });
  if (r.result?.exceptionDetails) throw new Error(r.result.exceptionDetails.exception?.description ?? "ошибка в окне");
  return r.result?.result?.value;
};
const click = async (p) => {
  if (!p) throw new Error("нет элемента для щелчка");
  await cdp("Input.dispatchMouseEvent", { type: "mouseMoved", x: p.x, y: p.y, button: "none" });
  await cdp("Input.dispatchMouseEvent", { type: "mousePressed", x: p.x, y: p.y, button: "left", buttons: 1, clickCount: 1 });
  await cdp("Input.dispatchMouseEvent", { type: "mouseReleased", x: p.x, y: p.y, button: "left", buttons: 0, clickCount: 1 });
};
// Открыть раздел «Люди» и вкладку «Организация» настоящими щелчками.
const openTab = async () => {
  if (await run(`return !!tabBtn('Организация')?.classList.contains('on') && !!people()?.offsetParent;`)) return true;
  await click(await run(`return center(await until(() => tabBtn('Люди'), 30000));`));
  await sleep(300);
  await click(await run(`return center(await until(() => tabBtn('Организация')));`));
  return await run(`return !!(await until(() => tabBtn('Организация')?.classList.contains('on') && people()?.querySelector('.org-select')));`);
};

try {
  if (phase === "status") {
    out("status:", await run(`return await status();`));
  } else if (phase === "wait") {
    // Ждать, пока очередь дойдёт до состояния: lists — перечень списков, people — список пройден,
    // totals — у всех списков известно число записей, done — фото спрошены и каталог записан.
    const [what, seconds] = (arg ?? "done:600").split(":");
    const ready = { lists: (s) => s.lists > 0, people: (s) => s.people > 0 && !s.listing, totals: (s) => s.lists > 0 && s.listsWithTotal === s.lists, done: (s) => s.people > 0 && !s.listing && s.pending === 0 && s.catalog }[what];
    const started = Date.now();
    let s = await run(`return await status();`);
    const seen = new Set([s.activity]);
    while (!ready(s) && Date.now() - started < Number(seconds) * 1000) {
      await sleep(5000);
      s = await run(`return await status();`);
      seen.add(s.activity);
    }
    out(`wait ${what}:`, { reached: ready(s), seconds: Math.round((Date.now() - started) / 1000), activities: [...seen], status: s });
  } else if (phase === "open") {
    out("opened:", { ok: await openTab() });
    await sleep(1500);
    out("view:", await run(`return view();`));
    out("status:", await run(`return await status();`));
  } else if (phase === "person") {
    // Выбрать первого человека с фото (по базе) и посмотреть карточку справа.
    await openTab();
    const picked = await run(`
      const got = await invoke('org_people', { query: '', withPhoto: true });
      const want = got.people[0]?.email;
      if (!want) return { withPhoto: 0 };
      const i = (await invoke('org_people', { query: '', withPhoto: false })).people.findIndex((p) => p.email === want);
      return { withPhoto: got.total, index: i, point: center(rows()[i]) };
    `);
    out("picked:", { withPhoto: picked.withPhoto, index: picked.index });
    if (picked.point) {
      await click(picked.point);
      out("card:", await run(`
        const img = await until(() => { const i = people().querySelector('.detail .org-photo'); return i && i.complete && i.naturalWidth ? i : null; }, 6000);
        const d = people().querySelector('.detail');
        return { photo: !!img, natural: img ? img.naturalWidth + 'x' + img.naturalHeight : null, shown: img ? Math.round(img.getBoundingClientRect().width) + 'x' + Math.round(img.getBoundingClientRect().height) : null,
          badgeNumbers: digits(d.querySelector('.badge')?.textContent), titleLen: (d.querySelector('.title')?.textContent ?? '').trim().length, facts: d.querySelectorAll('.fact').length, buttons: d.querySelectorAll('.head-actions .btn').length,
          rowOn: !!people().querySelector('.list .row.on'), insideWindow: (() => { const r = d.getBoundingClientRect(); return r.right <= innerWidth + 1 && r.bottom <= innerHeight + 1; })() };
      `));
    }
  } else if (phase === "keys") {
    // Стрелки в строке поиска двигают выбор по списку.
    await openTab();
    await click(await run(`return center(people().querySelector('.search input'));`));
    const at = () => run(`return rows().findIndex((r) => r.classList.contains('on'));`);
    const press = async (name, code) => {
      const base = { key: name, code: name, windowsVirtualKeyCode: code, nativeVirtualKeyCode: code };
      await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", ...base });
      await cdp("Input.dispatchKeyEvent", { type: "keyUp", ...base });
      await sleep(150);
    };
    const before = await at();
    await press("ArrowDown", 40);
    await press("ArrowDown", 40);
    const down = await at();
    await press("ArrowUp", 38);
    out("keys:", { before, down, up: await at(), cardFollows: await run(`return !!people().querySelector('.detail .title');`) });
  } else if (phase === "folder") {
    // «Папка с фото»: команда открывает Проводник на папке раздела.
    out("folder:", await run(`try { await invoke('org_open_folder'); return { ok: true }; } catch (e) { return { ok: false, error: String(e).length }; }`));
  } else if (phase === "filter") {
    await openTab();
    const before = await run(`return view().rows;`);
    await click(await run(`return center(people().querySelector('.org-bar .org-check input'));`));
    await sleep(700);
    const on = await run(`return { rows: view().rows, thumbs: view().thumbs, checked: people().querySelector('.org-bar .org-check input').checked, summaryNumbers: view().summaryNumbers };`);
    await click(await run(`return center(people().querySelector('.org-bar .org-check input'));`));
    await sleep(700);
    out("filter:", { before, on, after: await run(`return view().rows;`) });
  } else if (phase === "search") {
    // Запрос — первые буквы имени первого человека списка: сами буквы не печатаются.
    await openTab();
    const before = await run(`return view().rows;`);
    await click(await run(`return center(people().querySelector('.search input'));`));
    const len = await run(`const n = (rows()[0]?.querySelector('.name')?.textContent ?? '').trim().split(/\\s+/)[0].slice(0, 4); window.__orgQuery = n; return n.length;`);
    const q = await run(`return window.__orgQuery;`);
    await cdp("Input.insertText", { text: q });
    await sleep(900);
    const found = await run(`const first = (rows()[0]?.querySelector('.name')?.textContent ?? '').toLowerCase(); return { rows: view().rows, firstMatches: first.includes(window.__orgQuery.toLowerCase()), summaryNumbers: view().summaryNumbers };`);
    // Очистить строку поиска.
    await run(`const i = people().querySelector('.search input'); i.focus(); i.select(); return 1;`);
    await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "Backspace", code: "Backspace", windowsVirtualKeyCode: 8, nativeVirtualKeyCode: 8 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Backspace", code: "Backspace", windowsVirtualKeyCode: 8, nativeVirtualKeyCode: 8 });
    await sleep(900);
    out("search:", { queryLen: len, before, found, after: await run(`delete window.__orgQuery; return { rows: view().rows, empty: people().querySelector('.search input').value === '' };`) });
  } else if (phase === "toggle") {
    // Выключить и снова включить фоновую загрузку флажком внизу списка.
    await openTab();
    await click(await run(`return center(people().querySelector('.org-foot .org-check input'));`));
    await sleep(900);
    const off = await run(`const s = await status(); return { enabled: s.enabled, activity: s.activity, checked: people().querySelector('.org-foot .org-check input').checked, summaryLen: view().summaryLen };`);
    await click(await run(`return center(people().querySelector('.org-foot .org-check input'));`));
    await sleep(900);
    out("toggle:", { off, on: await run(`const s = await status(); return { enabled: s.enabled, activity: s.activity, checked: people().querySelector('.org-foot .org-check input').checked };`) });
  } else if (phase === "list") {
    // Выбрать другой список: «small» — самый маленький непустой с известным числом, «back» — список по умолчанию (группа 1002).
    await openTab();
    out("list:", await run(`
      const s = await invoke('org_status');
      const want = ${JSON.stringify(arg ?? "small")} === 'back' ? s.lists.find((l) => l.group === 1002) ?? s.lists[0]
        : s.lists.filter((l) => l.id !== s.list_id && (l.total ?? 0) > 0).sort((a, b) => a.total - b.total)[0];
      if (!want) return { found: false };
      const sel = people().querySelector('.org-select');
      sel.value = want.id;
      sel.dispatchEvent(new Event('change', { bubbles: true }));
      await wait(1200);
      const t = await status();
      return { found: true, wantTotal: want.total, group: t.group, people: t.people, listing: t.listing, activity: t.activity, selectShows: sel.value === want.id, view: view() };
    `));
  } else if (phase === "shot") {
    // Снимок с размытыми именами, должностями, адресами и фото: виден только макет.
    await openTab();
    await run(`
      const st = document.createElement('style');
      st.id = 'org-shot-blur';
      st.textContent = '.people-section .name, .people-section .line, .people-section .title, .people-section .sub, .people-section dd, .people-section img, .people-section .org-select, .people-section .row > :first-child, .people-section .head > :first-child { filter: blur(7px) !important; }';
      document.head.append(st);
      await wait(300);
      return 1;
    `);
    const box = await run(`const r = people().getBoundingClientRect(); return { x: r.left, y: r.top, width: r.width, height: r.height, scale: 1 };`);
    const shot = await cdp("Page.captureScreenshot", { format: "png", clip: box });
    await run(`document.getElementById('org-shot-blur')?.remove(); return 1;`);
    writeFileSync(arg, Buffer.from(shot.result.data, "base64"));
    console.log("снимок:", arg);
  } else if (phase === "close") {
    await run(`invoke('window_close_confirmed').catch(() => invoke('plugin:window|close', { label: 'main' }).catch(() => {})); return 1;`).catch(() => {});
    console.log("close sent");
  } else {
    console.log("нет такой проверки");
  }
  if (errors.length) out("errors in window:", { count: errors.length, first: errors[0] });
} finally {
  try { ws.close(); } catch {}
}
process.exit(0);
