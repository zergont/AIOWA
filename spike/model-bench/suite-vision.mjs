// Замер 3: картинки (МТ-3.3). Шильдик, таблица, страница с печатью, мелкий шрифт, диаграмма —
// нарисованы сценарием make-images.ps1 (Windows, System.Drawing). Заодно проверяется, в каком
// виде сервер принимает картинку из результата инструмента и сколько токенов она стоит.

import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { HERE } from './lib.mjs';

const T = (x, y, text, size, o = {}) => ({ type: 'text', x, y, text, size, font: o.font || 'Arial', color: o.color || '#111111', bold: o.bold || false, angle: o.angle || 0 });
const R = (x, y, w, h, color = '#111111', stroke = 2) => ({ type: 'rect', x, y, w, h, color, stroke });
const L = (x, y, x2, y2, color = '#111111', stroke = 1) => ({ type: 'line', x, y, x2, y2, color, stroke });
const F = (x, y, w, h, color) => ({ type: 'fill', x, y, w, h, color });

function tableItems() {
  const cols = [30, 90, 520, 660, 810, 970];
  const rows = [['№', 'Наименование', 'Кол-во', 'Цена', 'Сумма'], ['1', 'Масло моторное 15W-40', '200 л', '205,00', '41 000,00'], ['2', 'Фильтр топливный', '12 шт.', '790,00', '9 480,00'], ['3', 'Антифриз', '60 л', '187,00', '11 220,00'], ['4', 'Ремень приводной', '8 шт.', '1 450,00', '11 600,00']];
  const items = [T(30, 20, 'Спецификация к счёту № 2311 от 01.12.2026', 26, { bold: true }), F(30, 70, 940, 50, '#e6e9ef')];
  rows.forEach((row, i) => {
    const y = 70 + i * 50;
    row.forEach((cell, c) => items.push(T(cols[c] + 10, y + 12, cell, 22, { bold: i === 0 })));
    items.push(L(30, y, 970, y));
  });
  items.push(L(30, 320, 970, 320));
  cols.forEach((x) => items.push(L(x, 70, x, 320)));
  items.push(T(600, 340, 'Итого: 73 300,00 руб.', 26, { bold: true }));
  return items;
}

function letterItems() {
  const body = ['Уважаемый Андрей Николаевич!', '', 'По данным нашего учёта, за ООО «Северный ветер» числится', 'задолженность за поставленные в ноябре материалы.', 'Просим оплатить задолженность в размере 148 700 руб.', 'в срок до 20.12.2026.', '', 'Акт сверки взаиморасчётов прилагаем.'];
  const items = [T(70, 60, 'ООО «Техснаб»', 30, { bold: true, font: 'Times New Roman' }), T(70, 105, 'г. Москва, ул. Складская, д. 4', 18, { font: 'Times New Roman' }), L(70, 140, 830, 140, '#111111', 2), T(70, 160, 'Исх. № 314/12 от 08.12.2026', 22, { font: 'Times New Roman' }), T(520, 160, 'Директору по эксплуатации', 22, { font: 'Times New Roman' }), T(520, 190, 'ООО «Северный ветер»', 22, { font: 'Times New Roman' }), T(520, 220, 'Соколову А. Н.', 22, { font: 'Times New Roman' })];
  body.forEach((line, i) => items.push(T(70, 320 + i * 36, line, 24, { font: 'Times New Roman' })));
  items.push(T(70, 720, 'Менеджер', 24, { font: 'Times New Roman' }), L(220, 745, 420, 745), T(440, 720, 'Орлов Д. С.', 24, { font: 'Times New Roman' }));
  items.push({ type: 'ellipse', x: 250, y: 640, w: 230, h: 230, color: '#2a4fb5', stroke: 5 }, { type: 'ellipse', x: 275, y: 665, w: 180, h: 180, color: '#2a4fb5', stroke: 2 });
  items.push(T(292, 760, 'ООО «ТЕХСНАБ»', 20, { color: '#2a4fb5', bold: true, angle: -18 }), T(300, 795, 'ОГРН 1027700000000', 13, { color: '#2a4fb5', angle: -18 }));
  return items;
}

function chartItems() {
  const bars = [['Сен', 120], ['Окт', 180], ['Ноя', 260], ['Дек', 90]];
  const items = [T(40, 20, 'Расход топлива по месяцам, т', 26, { bold: true }), L(80, 80, 80, 420, '#111111', 2), L(80, 420, 760, 420, '#111111', 2)];
  bars.forEach(([name, v], i) => {
    const x = 140 + i * 150;
    items.push(F(x, 420 - v, 90, v, '#3b7dd8'), T(x + 22, 432, name, 22));
  });
  return items;
}

const IMAGES = [
  { file: 'plate.png', width: 900, height: 470, background: '#c9ccd1', items: [R(14, 14, 872, 442, '#333333', 4), T(60, 46, 'ДИЗЕЛЬ-ГЕНЕРАТОРНАЯ УСТАНОВКА', 36, { bold: true }), T(60, 120, 'Модель: АД-500С-Т400-2РМ', 30), T(60, 172, 'Зав. №: 2607314', 30), T(60, 224, 'Мощность: 500 кВт / 625 кВА', 30), T(60, 276, 'Напряжение: 400 В     Частота: 50 Гц', 30), T(60, 328, 'Год выпуска: 2024     Масса: 6850 кг', 30), T(60, 392, 'Сделано в России', 22)] },
  { file: 'table.png', width: 1000, height: 400, background: '#ffffff', items: tableItems() },
  { file: 'letter.png', width: 900, height: 1000, background: '#fdfdf8', items: letterItems() },
  { file: 'small.png', width: 900, height: 160, background: '#ffffff', items: [T(30, 30, 'Примечание к паспорту изделия', 20, { bold: true }), T(30, 75, 'Сертификат соответствия № 03457 выдан органом по сертификации, срок действия до 14.03.2029.', 13), T(30, 100, 'Гарантийный срок хранения — 18 месяцев со дня изготовления. Партия № 7715.', 13)] },
  { file: 'chart.png', width: 800, height: 480, background: '#ffffff', items: chartItems() },
];

const CASES = [
  { id: 'шильдик', file: 'plate.png', q: 'Какой заводской номер и какая масса указаны на шильдике?', need: ['2607314', '6850'] },
  { id: 'таблица', file: 'table.png', q: 'По таблице: какая сумма по позиции «Антифриз» и каков итог?', need: ['11220', '73300'] },
  { id: 'письмо с печатью', file: 'letter.png', q: 'Какой исходящий номер у письма, какую сумму и до какой даты просят оплатить? Чья печать стоит на письме?', need: ['314/12', '148700', '20.12', 'техснаб'] },
  { id: 'мелкий шрифт', file: 'small.png', q: 'До какой даты действует сертификат, какой у него номер и какой номер партии?', need: ['14.03.2029', '03457', '7715'] },
  { id: 'диаграмма', file: 'chart.png', q: 'В каком месяце расход топлива наибольший, а в каком наименьший?', need: ['ноя', 'дек'] },
];

const flat = (s) => String(s || '').toLowerCase().replace(/ё/g, 'е').replace(/[\s  ]/g, '');
const hasAll = (text, need) => need.every((n) => flat(text).includes(flat(n)));

function ensureImages(dir) {
  mkdirSync(dir, { recursive: true });
  if (IMAGES.every((i) => existsSync(join(dir, i.file)))) return;
  const spec = join(dir, 'spec.json');
  writeFileSync(spec, JSON.stringify(IMAGES), 'utf8');
  const r = spawnSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', join(HERE, 'make-images.ps1'), spec, dir], { encoding: 'utf8' });
  if (r.status !== 0 || !IMAGES.every((i) => existsSync(join(dir, i.file)))) throw new Error(`картинки не нарисованы: ${(r.stderr || r.stdout || '').slice(0, 400)}`);
}

export async function suiteVision(client, opts) {
  const dir = opts.images && opts.images !== true ? opts.images : join(HERE, 'out', 'images');
  ensureImages(dir);
  const part = (file) => ({ type: 'image_url', image_url: { url: `data:image/png;base64,${readFileSync(join(dir, file)).toString('base64')}` } });
  const runs = [];
  const note = (rec, extra = '') => console.log(`  ${rec.ok ? 'да ' : 'НЕТ'} ${rec.id.padEnd(22)} ${(rec.ms / 1000).toFixed(1)} с, вход ${rec.prompt ?? '?'}${extra}${rec.error ? ` ошибка: ${rec.error.slice(0, 200)}` : ''}`);

  for (const c of CASES) {
    const r = await client.chat({ messages: [{ role: 'user', content: [{ type: 'text', text: `${c.q} Отвечай коротко.` }, part(c.file)] }], max_tokens: 4000 });
    const rec = { id: c.id, ok: r.ok && hasAll(r.content, c.need), ms: r.ms, finish: r.finish, prompt: r.usage?.prompt ?? null, answer: (r.content || '').slice(0, 300), error: r.error };
    runs.push(rec);
    note(rec);
  }

  // Цена картинки в токенах: тот же вопрос без картинки.
  const base = await client.chat({ messages: [{ role: 'user', content: [{ type: 'text', text: `${CASES[0].q} Отвечай коротко.` }] }], max_tokens: 2000 });
  const imageTokens = base.usage?.prompt && runs[0].prompt ? runs[0].prompt - base.usage.prompt : null;

  // Пять картинок одним запросом.
  {
    const content = [{ type: 'text', text: 'Перед тобой пять изображений. На одном из них таблица: назови её итог. На другом шильдик: назови заводской номер. Отвечай коротко.' }, ...IMAGES.map((i) => part(i.file))];
    const r = await client.chat({ messages: [{ role: 'user', content }], max_tokens: 4000 });
    const rec = { id: 'пять картинок сразу', ok: r.ok && hasAll(r.content, ['73300', '2607314']), ms: r.ms, finish: r.finish, prompt: r.usage?.prompt ?? null, answer: (r.content || '').slice(0, 300), error: r.error };
    runs.push(rec);
    note(rec);
  }

  // Картинка из результата инструмента: а) прямо в сообщении tool; б) следом сообщением user.
  const tool = [{ type: 'function', function: { name: 'get_attachment_pages', description: 'Страницы вложения картинками.', parameters: { type: 'object', properties: { attachment_id: { type: 'integer' } }, required: ['attachment_id'] } } }];
  const head = [{ role: 'user', content: 'Посмотри вложение 5001 (фото шильдика) и назови заводской номер.' }, { role: 'assistant', content: '', tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'get_attachment_pages', arguments: '{"attachment_id":5001}' } }] }];
  const variants = [
    ['картинка в tool', [...head, { role: 'tool', tool_call_id: 'call_1', content: [{ type: 'text', text: 'Вложение 5001, страница 1:' }, part('plate.png')] }]],
    ['картинка следом в user', [...head, { role: 'tool', tool_call_id: 'call_1', content: 'Вложение 5001: 1 страница, картинка приложена следующим сообщением.' }, { role: 'user', content: [{ type: 'text', text: '[страница 1 вложения 5001 из результата инструмента]' }, part('plate.png')] }]],
  ];
  const toolImage = {};
  for (const [id, messages] of variants) {
    const r = await client.chat({ messages, tools: tool, max_tokens: 4000 });
    const rec = { id, ok: r.ok && hasAll(r.content, ['2607314']), ms: r.ms, finish: r.finish, prompt: r.usage?.prompt ?? null, answer: (r.content || '').slice(0, 300), error: r.error };
    toolImage[id] = rec.ok;
    runs.push(rec);
    note(rec);
  }

  const plain = runs.slice(0, CASES.length);
  return { summary: { suite: 'vision', model: client.label, cases: plain.length, correct: plain.filter((x) => x.ok).length, wrong: plain.filter((x) => !x.ok).map((x) => x.id), image_tokens: imageTokens, five_images: runs.find((x) => x.id === 'пять картинок сразу').ok, image_in_tool: toolImage['картинка в tool'], image_after_tool: toolImage['картинка следом в user'], truncated: runs.filter((x) => x.finish === 'length').length, seconds: Math.round(runs.reduce((s, x) => s + x.ms, 0) / 1000) }, runs };
}
