/**
 * Справка программы (окно «Справка», F1). Текст — один файл на репозиторий и на окно:
 * `docs/help.md`, его заголовки второго уровня — разделы справки. Таблицы клавиш в текст не
 * вписаны: они строятся из `lib/hotkeys.ts`, чтобы справка не расходилась с действующими клавишами.
 */
import source from "../../../../docs/help.md?raw";
import { GLOBAL_HOTKEYS, LOCAL_HOTKEYS } from "./hotkeys";
import { parse, plain } from "./markdown";

export interface HelpSection {
  id: string;
  title: string;
  /** Текст раздела в разметке Markdown, без своего заголовка. */
  body: string;
  /** Заголовок и текст без разметки, в нижнем регистре: по нему ищет строка «Найти в справке». */
  text: string;
}

/** Строка `docs/help.md`, на месте которой окно ставит таблицы клавиш. */
const HOTKEYS_MARK = "<!-- hotkeys -->";

/** Клавиши, которые программа только гасит (перезагрузка и печать окна целиком): в справке не нужны. */
const HIDDEN_KEYS = new Set<string>(["reload", "print-window"]);

/** Названия мест из таблицы клавиш — словами справки, а не разработки. */
const PLACE_TITLES: Record<string, string> = {
  композер: "Письмо, которое вы пишете",
  "чип адресата": "Выбранный получатель",
  "поле адресатов": "Поля получателей",
  "текст письма (фрейм)": "Текст письма",
  "редактор письма и подписи": "Текст письма и подписи",
  "поле адреса ссылки": "Поле адреса ссылки",
  "модальные окна": "Окна поверх программы",
  "вопрос-подтверждение": "Вопрос программы",
  "предпросмотр вложения": "Просмотр вложения",
  "вкладки настроек": "Вкладки настроек",
};

/**
 * Описания клавиш для справки там, где строка таблицы написана для разработчика (что гасится, кто
 * ловит клавишу, «чип», «композер»). Остальные описания справка берёт из таблицы как есть.
 */
const HELP_TEXT: Record<string, string> = {
  settings: "Открыть настройки; в открытых настройках — закрыть их",
  search: "Поиск в почте; в тексте письма Ctrl+K вставляет ссылку",
  "new-mail": "Новое письмо",
  undo: "Отменить последнее удаление, перенос или архив, пока видна кнопка «Отменить»",
  reply: "Ответить на верхнее развёрнутое письмо",
  "reply-all": "Ответить всем на верхнее развёрнутое письмо",
  print: "Напечатать верхнее развёрнутое письмо",
  archive: "В архив выбранные беседы",
  "list-open": "Открыть беседу; в «Черновиках» — черновик для правки",
  "list-collapse": "Снять выбор нескольких бесед",
  "frame-print": "Напечатать это письмо",
  "composer-cancel": "Отменить письмо; если в нём есть правки, программа спросит, что с ним делать",
  "rcpt-add": "Добавить получателя; при открытых подсказках — выбранного в них",
  "rcpt-backspace": "В пустом поле — убрать последнего получателя",
  "rcpt-to-chips": "В пустом поле — перейти к уже добавленным получателям",
  "rcpt-close": "Закрыть подсказки",
  "rcpt-chip-move": "К соседнему, первому или последнему получателю",
  "rcpt-chip-remove": "Убрать получателя",
  "settings-close": "Закрыть настройки",
  "preview-close": "Закрыть просмотр; пока курсор внутри PDF — кнопкой «Закрыть»",
  "contact-back": "Назад к предыдущей карточке",
  "dialog-tab": "Переход по полям и кнопкам внутри окна",
};

const WHERE_TITLES = { everywhere: "Во всех разделах", mail: "Почта", calendar: "Календарь", people: "Люди" } as const;

const capital = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
/** Вертикальная черта разорвала бы строку таблицы. */
const cell = (s: string) => s.replace(/\|/g, "/");

interface KeyRow {
  id: string;
  keys: string;
  description: string;
}

function table(rows: readonly KeyRow[]): string {
  return ["| Клавиши | Действие |", "|---|---|", ...rows.map((r) => `| \`${cell(r.keys)}\` | ${cell(HELP_TEXT[r.id] ?? r.description)} |`)].join("\n");
}

/** Таблицы клавиш: общие — по разделам окна, остальные — по месту, где действуют. */
export function hotkeysMarkdown(): string {
  const groups = new Map<string, KeyRow[]>();
  const add = (title: string, row: KeyRow) => {
    const rows = groups.get(title);
    if (rows) rows.push(row);
    else groups.set(title, [row]);
  };
  for (const h of GLOBAL_HOTKEYS) {
    if (HIDDEN_KEYS.has(h.id)) continue;
    add(h.place ? capital(PLACE_TITLES[h.place] ?? h.place) : WHERE_TITLES[h.where], h);
  }
  for (const h of LOCAL_HOTKEYS) add(capital(PLACE_TITLES[h.place ?? ""] ?? h.place ?? WHERE_TITLES[h.where]), h);
  return [...groups].map(([title, rows]) => `### ${title}\n\n${table(rows)}`).join("\n\n");
}

/** Адрес раздела: порядковый номер — заголовки на русском, а номер переживает их правку в пределах окна. */
function sections(text: string): HelpSection[] {
  const out: HelpSection[] = [];
  let title: string | null = null;
  let lines: string[] = [];
  const flush = () => {
    if (title === null) return;
    const body = lines.join("\n").trim();
    out.push({ id: `s${out.length + 1}`, title, body, text: normalize(`${title}\n${plain(parse(body))}`) });
  };
  for (const line of text.replace(/\r\n?/g, "\n").split("\n")) {
    const m = /^##\s+(.+?)\s*$/.exec(line);
    if (m) {
      flush();
      title = m[1];
      lines = [];
    } else if (title !== null) {
      lines.push(line === HOTKEYS_MARK ? hotkeysMarkdown() : line);
    }
  }
  flush();
  return out;
}

export const HELP_SECTIONS: readonly HelpSection[] = sections(source);

/** Текст для сравнения: без регистра и «ё». Длину строки не меняет — по нему ставится подсветка. */
export function normalize(s: string): string {
  return s.toLowerCase().replace(/ё/g, "е");
}

/**
 * Слова запроса для поиска по справке. У слов от пяти букв отброшено окончание (до двух гласных,
 * «й», «ь»), чтобы «вложение» находило «вложения», а «папка» — «папки»; короткие ищутся как есть.
 */
export function queryStems(query: string): string[] {
  return normalize(query)
    .split(/\s+/)
    .filter(Boolean)
    .map((w) => (w.length >= 5 ? w.replace(/[аеиоуыэюяйь]{1,2}$/, "") : w));
}

/** Разделы, где встречаются все слова запроса; пустой запрос — все. */
export function findSections(query: string): readonly HelpSection[] {
  const stems = queryStems(query);
  if (!stems.length) return HELP_SECTIONS;
  return HELP_SECTIONS.filter((s) => stems.every((w) => s.text.includes(w)));
}
