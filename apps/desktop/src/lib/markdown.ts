/**
 * Разбор разметки Markdown в ответе модели (окно «Агент», docs/agent-design.md § 12).
 *
 * Ответ модели — текст. Из него строится дерево из разрешённого набора (абзацы, заголовки, списки,
 * таблицы, выделение, код, цитата), а рисует дерево компонент своими элементами: HTML от модели не
 * исполняется, потому что в дерево он попадает только буквами. Ссылки не превращаются в ссылки:
 * адрес мог прийти из чужого письма, и щелчок по нему — уже действие. Они печатаются текстом вместе
 * с адресом.
 */

export type Inline =
  | { t: "text"; s: string }
  | { t: "strong"; c: Inline[] }
  | { t: "em"; c: Inline[] }
  | { t: "code"; s: string };

export interface ListItem {
  c: Inline[];
  /** Вложенные списки и продолжение пункта. */
  children: Block[];
}

export type Align = "left" | "right" | "center" | null;

export type Block =
  | { t: "p"; c: Inline[] }
  | { t: "h"; level: 1 | 2 | 3; c: Inline[] }
  | { t: "list"; ordered: boolean; start: number; items: ListItem[] }
  | { t: "table"; align: Align[]; head: Inline[][]; rows: Inline[][][] }
  | { t: "code"; s: string }
  | { t: "quote"; c: Block[] }
  | { t: "hr" };

const FENCE = /^\s{0,3}(```+|~~~+)/;
const HEADING = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
const RULE = /^\s{0,3}(?:-{3,}|\*{3,}|_{3,})\s*$/;
const ITEM = /^(\s*)([-*+•]|\d{1,9}[.)])\s+(.*)$/;
const QUOTE = /^\s{0,3}>\s?(.*)$/;
const TABLE_RULE = /^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?\s*$/;

const blank = (line: string) => line.trim() === "";

/** Ячейки строки таблицы; `\|` — черта внутри ячейки. */
function cells(line: string): string[] {
  let s = line.trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|") && !s.endsWith("\\|")) s = s.slice(0, -1);
  const out: string[] = [];
  let cur = "";
  for (let i = 0; i < s.length; i++) {
    if (s[i] === "\\" && s[i + 1] === "|") {
      cur += "|";
      i++;
    } else if (s[i] === "|") {
      out.push(cur.trim());
      cur = "";
    } else {
      cur += s[i];
    }
  }
  out.push(cur.trim());
  return out;
}

const isTableStart = (lines: string[], i: number) => lines[i].includes("|") && i + 1 < lines.length && TABLE_RULE.test(lines[i + 1]) && lines[i + 1].includes("-") && cells(lines[i]).length === cells(lines[i + 1]).length;

/** Начинается ли со строки `i` что-то, кроме продолжения абзаца. */
function startsBlock(lines: string[], i: number): boolean {
  const l = lines[i];
  return FENCE.test(l) || HEADING.test(l) || RULE.test(l) || ITEM.test(l) || QUOTE.test(l) || isTableStart(lines, i);
}

const width = (indent: string) => indent.replace(/\t/g, "    ").length;

function parseList(lines: string[], from: number): [Block, number] {
  const first = ITEM.exec(lines[from])!;
  const base = width(first[1]);
  const ordered = /\d/.test(first[2]);
  const items: ListItem[] = [];
  let i = from;
  while (i < lines.length) {
    const m = ITEM.exec(lines[i]);
    if (!m || width(m[1]) !== base || /\d/.test(m[2]) !== ordered) break;
    const text = [m[3]];
    const rest: string[] = [];
    i++;
    // Продолжение пункта: строки с отступом глубже маркера (вложенный список, второй абзац) и
    // «ленивые» строки без отступа сразу за текстом пункта.
    while (i < lines.length) {
      const l = lines[i];
      if (blank(l)) {
        const next = lines.slice(i + 1).find((x) => !blank(x));
        if (next === undefined || width(/^\s*/.exec(next)![0]) <= base) break;
        rest.push("");
        i++;
        continue;
      }
      const indent = width(/^\s*/.exec(l)![0]);
      if (indent > base) {
        rest.push(l);
        i++;
      } else if (!rest.length && !startsBlock(lines, i)) {
        text.push(l.trim());
        i++;
      } else {
        break;
      }
    }
    const inner = rest.length ? Math.min(...rest.filter((l) => !blank(l)).map((l) => /^\s*/.exec(l)![0].length)) : 0;
    items.push({ c: inline(text.join("\n")), children: rest.length ? parse(rest.map((l) => l.slice(inner)).join("\n")) : [] });
    // Пустая строка между пунктами одного списка.
    if (i < lines.length && blank(lines[i])) {
      const next = lines.slice(i).findIndex((x) => !blank(x));
      const m2 = next >= 0 ? ITEM.exec(lines[i + next]) : null;
      if (m2 && width(m2[1]) === base && /\d/.test(m2[2]) === ordered) i += next;
    }
  }
  const start = ordered ? Number(/\d+/.exec(first[2])![0]) : 1;
  return [{ t: "list", ordered, start, items }, i];
}

/** Дерево блоков из текста модели. */
export function parse(source: string): Block[] {
  const lines = source.replace(/\r\n?/g, "\n").split("\n");
  const out: Block[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (blank(line)) {
      i++;
      continue;
    }
    const fence = FENCE.exec(line);
    if (fence) {
      const body: string[] = [];
      // Закрывает блок строка из тех же знаков, не короче открывающей.
      const closes = (l: string) => l.trim().length >= fence[1].length && [...l.trim()].every((c) => c === fence[1][0]);
      i++;
      while (i < lines.length && !closes(lines[i])) {
        body.push(lines[i]);
        i++;
      }
      i++;
      out.push({ t: "code", s: body.join("\n") });
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      out.push({ t: "h", level: Math.min(3, heading[1].length) as 1 | 2 | 3, c: inline(heading[2]) });
      i++;
      continue;
    }
    if (RULE.test(line)) {
      out.push({ t: "hr" });
      i++;
      continue;
    }
    if (isTableStart(lines, i)) {
      const head = cells(line);
      const align: Align[] = cells(lines[i + 1]).map((c) => (c.startsWith(":") && c.endsWith(":") ? "center" : c.endsWith(":") ? "right" : c.startsWith(":") ? "left" : null));
      const rows: Inline[][][] = [];
      i += 2;
      while (i < lines.length && !blank(lines[i]) && lines[i].includes("|")) {
        const row = cells(lines[i]);
        // Строка короче шапки дополняется пустыми ячейками, длиннее — обрезается.
        rows.push(head.map((_, n) => inline(row[n] ?? "")));
        i++;
      }
      out.push({ t: "table", align, head: head.map((c) => inline(c)), rows });
      continue;
    }
    if (ITEM.test(line)) {
      const [list, next] = parseList(lines, i);
      out.push(list);
      i = next;
      continue;
    }
    if (QUOTE.test(line)) {
      const body: string[] = [];
      while (i < lines.length && QUOTE.test(lines[i])) {
        body.push(QUOTE.exec(lines[i])![1]);
        i++;
      }
      out.push({ t: "quote", c: parse(body.join("\n")) });
      continue;
    }
    const text = [line.trim()];
    i++;
    while (i < lines.length && !blank(lines[i]) && !startsBlock(lines, i)) {
      text.push(lines[i].trim());
      i++;
    }
    out.push({ t: "p", c: inline(text.join("\n")) });
  }
  return out;
}

const WORD = /[\p{L}\p{N}]/u;

/** Где закрывается выделение `run`, открытое перед `from`; -1 — не закрывается. */
function closing(source: string, from: number, run: string): number {
  const ch = run[0];
  for (let j = from; j < source.length; j++) {
    if (source[j] === "\\") {
      j++;
      continue;
    }
    if (source[j] === "`") {
      const ticks = /^`+/.exec(source.slice(j))![0];
      const end = source.indexOf(ticks, j + ticks.length);
      if (end > 0) j = end + ticks.length - 1;
      continue;
    }
    if (!source.startsWith(run, j)) continue;
    if (run.length === 1 && (source[j + 1] === ch || source[j - 1] === ch)) {
      // Знак из пары «**» одиночное выделение не закрывает.
      if (source[j + 1] === ch) j++;
      continue;
    }
    if (/\s/.test(source[j - 1] ?? " ")) continue;
    if (run.length === 1 && WORD.test(source[j + 1] ?? " ")) continue;
    return j;
  }
  return -1;
}

/** Выделение внутри строки: `код`, **жирный**, *курсив*; ссылка печатается текстом с адресом. */
export function inline(source: string): Inline[] {
  const out: Inline[] = [];
  let text = "";
  const flush = () => {
    if (text) out.push({ t: "text", s: text });
    text = "";
  };
  let i = 0;
  while (i < source.length) {
    const ch = source[i];
    if (ch === "\\" && i + 1 < source.length && /[\\`*_[\]()#+\-.!|>~]/.test(source[i + 1])) {
      text += source[i + 1];
      i += 2;
      continue;
    }
    if (ch === "`") {
      const run = /^`+/.exec(source.slice(i))![0];
      const end = source.indexOf(run, i + run.length);
      if (end > i) {
        flush();
        out.push({ t: "code", s: source.slice(i + run.length, end).trim() });
        i = end + run.length;
        continue;
      }
    }
    if (ch === "*" || ch === "_") {
      const run = source.startsWith(ch + ch, i) ? ch + ch : ch;
      const before = source[i - 1] ?? " ";
      const after = source[i + run.length] ?? " ";
      // Одиночный знак внутри слова или числа (имя_файла, 2*3) — буква, а не выделение.
      const opens = !/\s/.test(after) && after !== ch && !(run.length === 1 && WORD.test(before));
      if (opens) {
        const end = closing(source, i + run.length + 1, run);
        if (end > i) {
          flush();
          const inner = inline(source.slice(i + run.length, end));
          out.push(run.length === 2 ? { t: "strong", c: inner } : { t: "em", c: inner });
          i = end + run.length;
          continue;
        }
      }
    }
    if (ch === "[") {
      const m = /^\[([^\]\n]*)\]\(([^)\s]*)(?:\s+"[^"]*")?\)/.exec(source.slice(i));
      if (m) {
        const [label, href] = [m[1].trim(), m[2].trim()];
        text += !href || label === href ? label || href : label ? `${label} (${href})` : href;
        i += m[0].length;
        continue;
      }
    }
    text += ch;
    i++;
  }
  flush();
  return out;
}

/** Текст дерева без разметки: для копирования ответа и проверок. */
export function plain(blocks: Block[]): string {
  const line = (c: Inline[]): string => c.map((n) => (n.t === "text" || n.t === "code" ? n.s : line(n.c))).join("");
  const block = (b: Block): string => {
    switch (b.t) {
      case "p":
      case "h":
        return line(b.c);
      case "list":
        return b.items.map((it, n) => `${b.ordered ? `${b.start + n}.` : "•"} ${line(it.c)}${it.children.length ? `\n${plain(it.children).replace(/^/gm, "  ")}` : ""}`).join("\n");
      case "table":
        return [b.head, ...b.rows].map((r) => r.map(line).join("\t")).join("\n");
      case "code":
        return b.s;
      case "quote":
        return plain(b.c).replace(/^/gm, "> ");
      case "hr":
        return "———";
    }
  };
  return blocks.map(block).join("\n\n");
}
