// Замеры моделей для агента AIOWA (docs/agent-design.md § 13).
//
//   node bench.mjs tools  --model q27-5090 [--effort low] [--only invoice,digest] [--budget-min 30]
//   node bench.mjs hard   --model q27-5090 [--effort xhigh]   — задачи потруднее, для сравнения уровней
//   node bench.mjs needle --model q27-5090 [--tokens 100000]
//   node bench.mjs vision --model q27-5090 [--images out/images]
//   node bench.mjs json   --model q27-5090
//   node bench.mjs speed  --model q27-5090
//
// Общие ключи: --base <адрес …/v1> (или переменная BENCH_BASE), --priority background|interactive,
// --out <папка итогов>. Все данные выдуманы; настоящая почта не читается.

import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { Client, parseArgs, HERE } from './lib.mjs';

const opts = parseArgs(process.argv.slice(2), { priority: 'background' });
const suite = opts._[0];
const base = opts.base || process.env.BENCH_BASE;
if (!suite || !base || !opts.model) {
  console.error('нужно: node bench.mjs <tools|hard|needle|vision|json|speed> --model <имя> --base <адрес …/v1>');
  process.exit(2);
}

const client = new Client({ base, model: opts.model, effort: opts.effort === true ? null : opts.effort, priority: opts.priority, timeoutMs: opts['timeout-s'] ? +opts['timeout-s'] * 1000 : 900000 });
const outDir = opts.out || join(HERE, 'out');
mkdirSync(outDir, { recursive: true });

const suites = {
  tools: async () => (await import('./suite-tools.mjs')).suiteTools(client, opts),
  hard: async () => (await import('./suite-tools.mjs')).suiteTools(client, opts, { name: 'hard', tasks: (await import('./tasks-hard.mjs')).HARD_TASKS }),
  needle: async () => (await import('./suite-needle.mjs')).suiteNeedle(client, opts),
  vision: async () => (await import('./suite-vision.mjs')).suiteVision(client, opts),
  json: async () => (await import('./suite-json.mjs')).suiteJson(client, opts),
  speed: async () => (await import('./suite-json.mjs')).suiteSpeed(client, opts),
};
if (!suites[suite]) {
  console.error(`нет такого замера: ${suite}`);
  process.exit(2);
}

console.log(`== ${suite} · ${client.label} · ${new Date().toISOString()}`);
const started = Date.now();
const result = await suites[suite]();
result.summary.wall_s = Math.round((Date.now() - started) / 1000);
const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19);
const file = join(outDir, `${suite}-${client.label.replace(/[^\w.@-]/g, '_')}-${stamp}.json`);
writeFileSync(file, JSON.stringify(result, null, 1), 'utf8');
console.log('ИТОГ', JSON.stringify(result.summary));
console.log(`файл: ${file}`);
