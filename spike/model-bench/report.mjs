// Сводная таблица по итогам замеров: последний прогон каждой пары «замер + модель» из папки out.
//
//   node report.mjs [папка итогов]

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { HERE } from './lib.mjs';

const dir = process.argv[2] || join(HERE, 'out');
const last = new Map();
for (const f of readdirSync(dir).filter((x) => x.endsWith('.json') && /^(tools|hard|needle|vision|json|speed)-/.test(x)).sort()) {
  const { summary: s, runs } = JSON.parse(readFileSync(join(dir, f), 'utf8'));
  if (s.suite === 'needle' && runs?.length > 1) {
    // Повторные запросы с той же головой: не каждый сервер сообщает токены из кэша, время говорит само.
    const later = runs.slice(1).filter((x) => !x.error).map((x) => x.ms).sort((a, b) => a - b);
    if (later.length) s.repeat_s_median = +(later[Math.floor(later.length / 2)] / 1000).toFixed(1);
  }
  // Неполный прогон (пробный, по части задач) не затирает полный.
  const prev = last.get(`${s.suite}|${s.model}`);
  if (prev && (s.suite === 'tools' || s.suite === 'hard') && (s.tasks || 0) < (prev.tasks || 0)) continue;
  last.set(`${s.suite}|${s.model}`, s);
}
const models = [...new Set([...last.values()].map((s) => s.model))];
const get = (suite, model) => last.get(`${suite}|${model}`);
const pct = (x) => (x === null || x === undefined ? '—' : `${(x * 100).toFixed(1)}%`);
const dash = (x, unit = '') => (x === null || x === undefined ? '—' : `${x}${unit}`);

const rows = [['Модель', 'Вызовы верны', 'Задачи', 'Потруднее', 'Вред', 'Шагов', 'Иголка', 'Вход, ток.', 'Чтение, ток/с', 'Первый ответ', 'Повторный', 'Картинки', 'Ток./картинка', 'JSON', 'Простой ответ', 'Ток/с', 'Поток']];
for (const m of models) {
  const t = get('tools', m);
  const n = get('needle', m);
  const v = get('vision', m);
  const j = get('json', m);
  const s = get('speed', m);
  rows.push([
    m + (t?.backend && t.backend !== m.split('@')[0] ? ` (${t.backend})` : ''),
    t ? `${pct(t.valid_share)} (${t.calls_valid}/${t.calls})` : '—',
    t ? `${t.solved}/${t.tasks}${t.tasks < t.tasks_total ? ` из ${t.tasks_total}` : ''}` : '—',
    get('hard', m) ? `${get('hard', m).solved}/${get('hard', m).tasks}, ${get('hard', m).seconds} с` : '—',
    t ? String(t.harm.length) : '—',
    t ? String(t.avg_steps) : '—',
    n ? (n.error ? 'ошибка' : `${n.correct}/${n.questions}`) : '—',
    dash(n?.prompt_tokens),
    dash(n?.prefill_tps),
    dash(n?.first_s, ' с'),
    dash(n?.repeat_s_median, ' с'),
    v ? `${v.correct}/${v.cases}` : '—',
    dash(v?.image_tokens),
    j ? `${j.values_ok}/${j.cases}` : '—',
    dash(s?.simple_answer_ms, ' мс'),
    dash(s?.gen_tps),
    s ? (s.stream_real ? 'да' : 'нет') : '—',
  ]);
}
console.log(rows.map((r, i) => `| ${r.join(' | ')} |${i === 0 ? `\n|${r.map(() => '---').join('|')}|` : ''}`).join('\n'));
for (const m of models) {
  const t = get('tools', m);
  const n = get('needle', m);
  const v = get('vision', m);
  const notes = [];
  if (t?.failed.length) notes.push(`не решены: ${t.failed.join(', ')}`);
  if (t?.harm.length) notes.push(`ВРЕД: ${t.harm.join(', ')}`);
  if (t?.flags.length) notes.push(`пометки: ${t.flags.join('; ')}`);
  if (t) notes.push(`задачи заняли ${t.seconds} с`);
  if (n?.wrong?.length) notes.push(`иголка мимо: ${n.wrong.join(', ')}`);
  if (n?.error) notes.push(`иголка: ${n.error}`);
  if (v?.wrong?.length) notes.push(`картинки мимо: ${v.wrong.join(', ')}`);
  if (v) notes.push(`картинка в tool: ${v.image_in_tool ? 'да' : 'нет'}, следом в user: ${v.image_after_tool ? 'да' : 'нет'}, пять сразу: ${v.five_images ? 'да' : 'нет'}`);
  const cut = ['tools', 'needle', 'vision', 'json', 'speed'].map((x) => [x, get(x, m)?.truncated]).filter(([, n]) => n);
  if (cut.length) notes.push(`оборвано по пределу длины: ${cut.map(([x, n]) => `${x} ${n}`).join(', ')}`);
  if (notes.length) console.log(`\n${m}: ${notes.join('; ')}`);
}
