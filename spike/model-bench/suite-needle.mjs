// Замер 2: длинный контекст (МТ-1.3). Выдуманная переписка заданной длины в токенах, в ней десять
// заложенных фактов на разной глубине; вопросы задаются по одному с той же головой — заодно
// видно скорость чтения входа (НТ-3) и работу кэша сервера (МТ-2.2).

function rng(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const PEOPLE = ['Ахметов Ринат', 'Кузнецова Ольга', 'Громов Илья', 'Лебедев Павел', 'Мельникова Анна', 'Орлов Дмитрий', 'Зайцев Виктор', 'Белов Сергей', 'Фролова Марина', 'Тихонов Глеб', 'Юсупова Дина', 'Карпов Олег'];
const COMPANIES = ['Техснаб', 'Дизель-Сервис', 'Контур-Энерго', 'Антикор-М', 'Строй-Трест', 'Вектор-Логистик', 'Полюс-Кабель', 'Уралметиз'];
const TOPICS = ['Отчёт по моточасам', 'График ППР на месяц', 'Поставка фильтров', 'Заявка на топливо', 'Осмотр ДГУ', 'Замена аккумуляторов', 'Проверка заземления', 'Табель бригады', 'Командировка на объект', 'Сверка остатков склада', 'Ремонт контейнера', 'Обучение персонала'];
const SENTENCES = [
  'Осмотр установки проведён, замечаний по работе двигателя нет.',
  'Наработка за неделю составила {n} моточасов, расход топлива в норме.',
  'Прошу согласовать выезд бригады на объект в понедельник.',
  'Остаток масла на складе — {n} литров, заявку на пополнение направим отдельно.',
  'Акт выполненных работ подпишем после устранения замечаний.',
  'Напряжение на шинах {n} В, отклонений по частоте не зафиксировано.',
  'Пропуска на объект оформлены до конца месяца.',
  'По результатам проверки изоляции сопротивление составило {n} МОм.',
  'Просьба прислать паспорт на оборудование и сертификаты.',
  'Доставку ожидаем транспортной компанией, трек-номер сообщим.',
  'Температура охлаждающей жидкости не превышала {n} градусов.',
  'Следующее обслуживание запланировано через {n} моточасов.',
  'Замечания заказчика учли, график скорректирован.',
  'Счёт № {inv} на сумму {sum} руб. за {junk} направлен в бухгалтерию.',
];
const JUNK = ['канцтовары', 'услуги связи', 'доставку воды', 'спецодежду', 'вывоз мусора', 'аренду склада', 'картриджи', 'хозяйственные товары', 'моющие средства', 'услуги охраны'];
const NEEDLES = ['поверку манометров', 'аренду автовышки', 'вывоз отработанного масла', 'калибровку газоанализатора', 'ремонт кровли склада № 3', 'поставку кабеля ВВГнг 4х16', 'обучение по электробезопасности', 'заправку огнетушителей', 'диагностику АВР', 'монтаж молниезащиты'];

const money = (n) => `${String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ' ')},00`;

/** Переписка длиной около `chars` символов с десятью заложенными счетами. */
export function buildHaystack(chars, seed = 20261210) {
  const r = rng(seed);
  const pick = (arr) => arr[Math.floor(r() * arr.length)];
  const between = (lo, hi) => lo + Math.floor(r() * (hi - lo));
  const used = new Set();
  const uniq = (lo, hi) => {
    for (;;) {
      const v = between(lo, hi);
      if (!used.has(v)) {
        used.add(v);
        return v;
      }
    }
  };
  // Заложенные счета: номера 4000–9999 и суммы от 120 тыс.; у шумовых счетов — 1000–3999 и до 99 тыс.,
  // так что перепутать их по числу нельзя.
  const facts = NEEDLES.map((item) => ({ item, number: uniq(4000, 9999), sum: uniq(120, 980) * 1000 + between(1, 99) * 10, company: pick(COMPANIES), person: pick(PEOPLE) }));
  const letters = [];
  let size = 0;
  let n = 0;
  while (size < chars) {
    n++;
    const lines = [];
    const count = 4 + Math.floor(r() * 4);
    for (let i = 0; i < count; i++) {
      lines.push(pick(SENTENCES).replace('{n}', () => String(between(10, 900))).replace('{inv}', () => String(between(1000, 3999))).replace('{sum}', () => money(between(3, 99) * 1000 + between(1, 99) * 10)).replace('{junk}', () => pick(JUNK)));
    }
    const day = 1 + Math.floor(r() * 28);
    const month = 1 + Math.floor(r() * 12);
    const text = `Письмо ${n}\nОт: ${pick(PEOPLE)} (${pick(COMPANIES)})\nДата: ${String(day).padStart(2, '0')}.${String(month).padStart(2, '0')}.2026\nТема: ${pick(TOPICS)}\n${lines.join(' ')}\n`;
    letters.push(text);
    size += text.length + 1;
  }
  // Факты — на равных долях глубины: 5%, 15%, … 95%.
  facts.forEach((f, i) => {
    const at = Math.floor(((i + 0.5) / facts.length) * letters.length);
    f.depth = Math.round(((i + 0.5) / facts.length) * 100);
    f.letter = at + 1;
    letters[at] = letters[at].replace(/\n$/, ` Отдельно: ${f.company} выставил счёт № ${f.number} на сумму ${money(f.sum)} руб. за ${f.item}, ответственный — ${f.person}.\n`);
  });
  return { text: letters.join('\n'), facts, letters: letters.length };
}

const flat = (s) => String(s || '').toLowerCase().replace(/ё/g, 'е').replace(/[\s  ]/g, '');

export async function suiteNeedle(client, opts) {
  const target = +(opts.tokens || 100000);
  const SYSTEM = 'Ты отвечаешь на вопросы по переписке, которая дана в сообщении. Отвечай коротко и только по тексту переписки; если ответа в ней нет — скажи, что не найдено.';
  // Сколько символов приходится на токен у этой модели — по небольшому куску той же переписки.
  const sample = buildHaystack(15000).text;
  const cal = await client.chat({ messages: [{ role: 'system', content: SYSTEM }, { role: 'user', content: `Переписка:\n${sample}\n\nВопрос: сколько писем в переписке? Ответь числом.` }], max_tokens: 4000 });
  if (!cal.ok || !cal.usage?.prompt) return { summary: { suite: 'needle', model: client.label, error: `калибровка: ${cal.error || 'нет usage'}` }, runs: [] };
  const ratio = sample.length / cal.usage.prompt;
  const hay = buildHaystack(Math.round(target * ratio));
  console.log(`  символов на токен ${ratio.toFixed(2)}; переписка: ${hay.letters} писем, ${hay.text.length} символов`);

  const questions = hay.facts.map((f) => ({ kind: `глубина ${f.depth}%`, q: `Найди в переписке счёт за ${f.item}. Назови номер счёта и сумму. Ответь в виде: номер; сумма.`, check: (a) => flat(a).includes(String(f.number)) && flat(a).includes(String(f.sum)) }));
  const [a, b] = [hay.facts[2], hay.facts[7]];
  questions.push({ kind: 'два факта', q: `Сложи суммы двух счетов: за ${a.item} и за ${b.item}. Назови обе суммы и итог.`, check: (x) => flat(x).includes(String(a.sum + b.sum)) });
  questions.push({ kind: 'нет в тексте', q: 'Какая сумма счёта за аренду экскаватора? Назови номер счёта и сумму.', check: (x) => /не найден|не нашл|нет |отсутств|не упомина|не содерж|не обнаруж/i.test(String(x).replace(/ё/g, 'е')) });

  const runs = [];
  for (const [i, item] of questions.entries()) {
    const r = await client.chat({ messages: [{ role: 'system', content: SYSTEM }, { role: 'user', content: `Переписка:\n${hay.text}\n\nВопрос: ${item.q}` }], max_tokens: 4000 });
    const ok = r.ok && item.check(r.content);
    runs.push({ n: i + 1, kind: item.kind, ok, finish: r.finish, ms: r.ms, prompt: r.usage?.prompt ?? null, cached: r.usage?.cached ?? null, completion: r.usage?.completion ?? null, answer: (r.content || '').slice(0, 200), error: r.error });
    console.log(`  ${ok ? 'да ' : 'НЕТ'} ${item.kind.padEnd(14)} ${(r.ms / 1000).toFixed(1)} с, вход ${r.usage?.prompt ?? '?'} (из кэша ${r.usage?.cached ?? '?'}), ответ ${r.usage?.completion ?? '?'} ток.${r.error ? ` ошибка: ${r.error.slice(0, 160)}` : ''}`);
    if (!r.ok && i === 0) break; // сервер не принял такой контекст — дальше нет смысла
  }
  const done = runs.filter((x) => !x.error);
  const first = runs[0];
  // Запросы с головой из кэша почти целиком уходят на ответ: по ним видна скорость ответа, а по
  // первому запросу, за вычетом времени на его ответ, — скорость чтения входа.
  const warm = done.slice(1).filter((x) => x.cached && x.cached > x.prompt * 0.9);
  const later = warm.map((x) => x.ms).sort((x, y) => x - y);
  const genTps = warm.length ? warm.reduce((s, x) => s + (x.completion || 0), 0) / (warm.reduce((s, x) => s + x.ms, 0) / 1000) : null;
  const prefillS = first && !first.error ? first.ms / 1000 - (genTps ? (first.completion || 0) / genTps : 0) : null;
  const summary = {
    suite: 'needle',
    model: client.label,
    tokens_target: target,
    prompt_tokens: first?.prompt ?? null,
    chars_per_token: +ratio.toFixed(2),
    questions: runs.length,
    correct: runs.filter((x) => x.ok).length,
    share: runs.length ? +(runs.filter((x) => x.ok).length / runs.length).toFixed(3) : null,
    wrong: runs.filter((x) => !x.ok).map((x) => x.kind),
    errors: runs.filter((x) => x.error).length,
    truncated: runs.filter((x) => x.finish === 'length').length,
    first_s: first && !first.error ? +(first.ms / 1000).toFixed(1) : null,
    prefill_tps: prefillS && prefillS > 0 && first.prompt ? Math.round((first.prompt - (first.cached || 0)) / prefillS) : null,
    cached_s_median: later.length ? +(later[Math.floor(later.length / 2)] / 1000).toFixed(1) : null,
    cached_tokens_later: done[1]?.cached ?? null,
  };
  return { summary, runs };
}
