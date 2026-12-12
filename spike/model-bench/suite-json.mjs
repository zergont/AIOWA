// Замеры 4 и 5: ответ по схеме JSON (МТ-3.4) и скорость (НТ-1, НТ-2).

import { validate } from './lib.mjs';

const SCHEMA = {
  type: 'object',
  properties: {
    number: { type: 'string', description: 'Номер счёта' },
    date: { type: 'string', description: 'Дата счёта, ГГГГ-ММ-ДД' },
    supplier: { type: 'string', description: 'Поставщик' },
    net: { type: 'number', description: 'Сумма без НДС' },
    vat: { type: 'number', description: 'НДС' },
    total: { type: 'number', description: 'Всего к оплате с НДС' },
    items: { type: 'array', items: { type: 'object', properties: { name: { type: 'string' }, qty: { type: 'number' }, sum: { type: 'number' } }, required: ['name', 'qty', 'sum'], additionalProperties: false } },
  },
  required: ['number', 'date', 'supplier', 'net', 'vat', 'total', 'items'],
  additionalProperties: false,
};

const INVOICES = [
  { text: 'ООО «Техснаб»\nСчёт на оплату № 2311 от 01.12.2026\n1. Масло моторное 15W-40 — 200 л — 41 000,00\n2. Фильтр топливный — 10 шт. — 9 500,00\nИтого без НДС: 50 500,00\nНДС 20%: 10 100,00\nВсего к оплате: 60 600,00 руб.', want: { number: '2311', date: '2026-12-01', net: 50500, vat: 10100, total: 60600, items: 2 } },
  { text: 'Счет № 58/А от 7 ноября 2026 г.\nПоставщик: ИП Карпов О. В.\nУслуги автокрана, 6 часов — 27 000 руб.\nНДС не облагается (0).\nК оплате: 27 000 руб.', want: { number: '58/А', date: '2026-11-07', net: 27000, vat: 0, total: 27000, items: 1 } },
  { text: 'ООО "Полюс-Кабель"   СЧЁТ №00417   дата 19.10.2026\nКабель ВВГнг 4х16 | 350 м | 189 000,00\nНаконечники | 40 шт | 3 200,00\nМуфта соединительная | 4 шт | 7 800,00\nСумма: 200 000,00; в т.ч. НДС 20% — 33 333,33; без НДС — 166 666,67', want: { number: '00417', date: '2026-10-19', net: 166666.67, vat: 33333.33, total: 200000, items: 3 } },
  { text: 'АО «Уралметиз». Счёт-договор № УМ-1205 от 23.09.2026.\nБолт М16х60, 500 шт. — 14 500,00\nГайка М16, 500 шт. — 6 000,00\nШайба 16, 1000 шт. — 3 500,00\nБез НДС 24 000,00, НДС (20%) 4 800,00, итого 28 800,00.', want: { number: 'УМ-1205', date: '2026-09-23', net: 24000, vat: 4800, total: 28800, items: 3 } },
];

const near = (a, b) => typeof a === 'number' && Math.abs(a - b) < 0.011;
const sameId = (a, b) => String(a).replace(/[\s№#]/g, '').toLowerCase() === String(b).replace(/\s/g, '').toLowerCase();

export async function suiteJson(client) {
  const runs = [];
  for (const [i, inv] of INVOICES.entries()) {
    const body = { messages: [{ role: 'system', content: 'Извлеки реквизиты счёта и верни JSON строго по схеме. Номер счёта — строкой, как в документе, без знака «№»; суммы и количества — числами; дата — ГГГГ-ММ-ДД.' }, { role: 'user', content: inv.text }], max_tokens: 4000, response_format: { type: 'json_schema', json_schema: { name: 'invoice', schema: SCHEMA, strict: true } } };
    const r = await client.chat(body);
    const rec = { n: i + 1, http: r.status, finish: r.finish, parsed: false, schema_ok: false, values_ok: false, ms: r.ms, error: r.error };
    if (r.ok) {
      try {
        const v = JSON.parse(r.content);
        rec.parsed = true;
        const errs = validate(SCHEMA, v);
        rec.schema_ok = errs.length === 0;
        rec.schema_error = errs[0] || null;
        const w = inv.want;
        rec.values_ok = rec.schema_ok && sameId(v.number, w.number) && v.date === w.date && near(v.net, w.net) && near(v.vat, w.vat) && near(v.total, w.total) && v.items.length === w.items;
        if (!rec.values_ok) rec.got = { number: v.number, date: v.date, net: v.net, vat: v.vat, total: v.total, items: v.items?.length };
      } catch {
        rec.raw = (r.content || '').slice(0, 200);
      }
    }
    runs.push(rec);
    console.log(`  счёт ${rec.n}: HTTP ${rec.http}, JSON ${rec.parsed ? 'да' : 'НЕТ'}, схема ${rec.schema_ok ? 'да' : 'НЕТ'}, значения ${rec.values_ok ? 'да' : 'НЕТ'}, ${(r.ms / 1000).toFixed(1)} с${rec.got ? ` получено ${JSON.stringify(rec.got)}` : ''}${rec.error ? ` ${rec.error.slice(0, 160)}` : ''}`);
  }
  return { summary: { suite: 'json', model: client.label, cases: runs.length, parsed: runs.filter((x) => x.parsed).length, schema_ok: runs.filter((x) => x.schema_ok).length, values_ok: runs.filter((x) => x.values_ok).length, truncated: runs.filter((x) => x.finish === 'length').length }, runs };
}

export async function suiteSpeed(client) {
  const runs = [];
  const cases = [
    ['простой вопрос', 'Сколько будет 17 * 23? Ответь одним числом.', 4000],
    ['простой вопрос', 'Как называется столица Франции? Одним словом.', 4000],
    ['длинный ответ', 'Напиши 25 пронумерованных коротких фактов о дизель-генераторах, по одному предложению каждый. Больше ничего не пиши.', 6000],
    ['длинный ответ', 'Напиши 25 пронумерованных коротких советов по хранению дизельного топлива, по одному предложению каждый. Больше ничего не пиши.', 6000],
  ];
  // Сервер может отдавать «поток» одним куском в конце (так делает шлюз автора), поэтому скорость
  // считается по целому ответу: токены ответа на всё время запроса. Настоящий ли поток — отдельно.
  for (const [kind, q, max] of cases) {
    const r = await client.chat({ messages: [{ role: 'user', content: q }], max_tokens: max });
    const tps = r.ok && r.usage?.completion ? +((r.usage.completion / r.ms) * 1000).toFixed(1) : null;
    runs.push({ kind, ms: r.ms, completion: r.usage?.completion ?? null, finish: r.finish, tps, error: r.error });
    console.log(`  ${kind}: ${r.ms} мс, токенов ответа ${r.usage?.completion ?? '?'}, ${tps ?? '?'} ток/с${r.error ? ` ${r.error.slice(0, 160)}` : ''}`);
  }
  const s = await client.chat({ messages: [{ role: 'user', content: 'Напиши 15 пронумерованных коротких фактов о подшипниках, по одному предложению каждый. Больше ничего не пиши.' }], max_tokens: 6000 }, { stream: true });
  const streamReal = s.ok && s.ttftMs !== null ? s.ttftMs < s.ms * 0.5 : null;
  runs.push({ kind: 'поток', ttftMs: s.ttftMs, ms: s.ms, finish: s.finish, real: streamReal, error: s.error });
  console.log(`  поток: первый кусок ${s.ttftMs ?? '—'} мс из ${s.ms} мс — ${streamReal ? 'настоящий' : 'ответ приходит целиком'}`);
  const simple = runs.filter((x) => x.kind === 'простой вопрос' && !x.error).map((x) => x.ms);
  const long = runs.filter((x) => x.kind === 'длинный ответ' && x.tps).map((x) => x.tps);
  return { summary: { suite: 'speed', model: client.label, simple_answer_ms: simple.length ? Math.max(...simple) : null, gen_tps: long.length ? +(long.reduce((a, x) => a + x, 0) / long.length).toFixed(1) : null, stream_real: streamReal, truncated: runs.filter((x) => x.finish === 'length').length }, runs };
}
