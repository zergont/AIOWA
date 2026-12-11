// Прогон нескольких замеров по нескольким моделям подряд (у каждой головы шлюза одно место,
// поэтому внутри одного потока — строго по очереди). Модель с уровнем рассуждений: q27-5090@low.
//
//   node matrix.mjs --models fast,q27-5090@low --suites speed,json,vision,tools,needle --base <адрес …/v1>
//
// Остальные ключи уходят в bench.mjs как есть (--tokens, --budget-min, --priority …).

import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { parseArgs, HERE } from './lib.mjs';

const opts = parseArgs(process.argv.slice(2));
const models = String(opts.models || '').split(',').filter(Boolean);
const suites = String(opts.suites || 'speed,json,vision,tools,needle').split(',').filter(Boolean);
if (!models.length) {
  console.error('нужно: node matrix.mjs --models <список> [--suites <список>] --base <адрес>');
  process.exit(2);
}
const pass = [];
for (const [k, v] of Object.entries(opts)) {
  if (['_', 'models', 'suites'].includes(k)) continue;
  pass.push(`--${k}`);
  if (v !== true) pass.push(String(v));
}
for (const m of models) {
  const [model, effort] = m.split('@');
  for (const suite of suites) {
    const args = [join(HERE, 'bench.mjs'), suite, '--model', model, ...(effort ? ['--effort', effort] : []), ...pass];
    const r = spawnSync(process.execPath, args, { stdio: 'inherit' });
    if (r.status !== 0) console.log(`!! ${suite} · ${m}: код выхода ${r.status}`);
  }
}
