/**
 * Общие слова и разбор для окна «Агент», полосы «Черновик от агента» и окна письма
 * (docs/agent-design.md § 6 и § 12): пометки подготовленного письма, предмет шага, итог хода.
 */
import type { AgentChildRun, AgentHint, AgentItem, AgentMark, AgentMemoryChange, AgentNoteKind, AgentNoteSource, AgentNoteVersion, AgentSchedule, AgentScheduleChange, AgentScheduleRun, AgentSource, AgentStep, AgentTarget, AgentTurnEnd, ComposeRecipient } from "./api";

/** Что читает вызов инструмента: письмо, беседу или вложение. Тот же разбор, что в `labels.rs`. */
export function targetOf(tool: string, args: Record<string, unknown> | null | undefined): AgentTarget | null {
  const pick = (kind: AgentTarget["kind"], key: string): AgentTarget | null => {
    const id = args?.[key];
    return typeof id === "number" && Number.isSafeInteger(id) && id > 0 ? { kind, id } : null;
  };
  if (tool === "get_message") return pick("message", "message_id");
  if (tool === "get_conversation") return pick("conversation", "conversation_id");
  if (tool === "get_attachment" || tool === "get_attachment_pages") return pick("attachment", "attachment_id");
  return null;
}

export const hintKey = (t: AgentTarget): string => `${t.kind}:${t.id}`;

const TARGET_WORD: Record<AgentTarget["kind"], string> = { message: "письмо", conversation: "беседа", attachment: "вложение" };

/** Предмет шага словами: «письмо „Счёт“ (Иванов)»; без подписи из базы — просто вид. */
export function targetText(t: AgentTarget, hints: Record<string, AgentHint>): string {
  const h = hints[hintKey(t)];
  if (!h) return TARGET_WORD[t.kind];
  const title = h.title.trim() || "(без темы)";
  return `${TARGET_WORD[t.kind]} «${title}»${h.from ? ` (${h.from})` : ""}`;
}

/** Что читалось до подготовки письма: без повторов, только то, что можно открыть. */
export function sourceTargets(sources: AgentSource[]): AgentTarget[] {
  const seen = new Set<string>();
  const out: AgentTarget[] = [];
  for (const s of sources) {
    const t = targetOf(s.tool, s.args);
    if (!t || seen.has(hintKey(t))) continue;
    seen.add(hintKey(t));
    out.push(t);
  }
  return out;
}

/** Пометка словами для владельца ящика (в базе агента её текст написан для модели и журнала). */
export function markText(m: AgentMark): string {
  switch (m.kind) {
    case "new_address":
      return m.origin ? "новый адрес: в переписке и в адресной книге его нет, агент взял его из текста письма" : "новый адрес: в переписке и в адресной книге его нет, и ты его не называл";
    case "foreign_attachment":
      return "вложение из другой переписки: ты его не называл";
    case "disk_file":
      return "файл с диска: ты его не называл";
  }
}

/** Откуда взято помеченное: предмет шага и строка, где оно стояло. */
export function markOrigin(m: AgentMark, hints: Record<string, AgentHint> = {}): string | null {
  if (!m.origin) return null;
  let args: Record<string, unknown> | null = null;
  try {
    const parsed: unknown = JSON.parse(m.origin.args);
    if (parsed && typeof parsed === "object") args = parsed as Record<string, unknown>;
  } catch {
    args = null;
  }
  const t = targetOf(m.origin.tool, args);
  const where = t ? targetText(t, hints) : m.origin.tool === "search_mail" ? "выдача поиска" : "прочитанное агентом";
  const line = m.origin.line.trim();
  return line ? `${where}, строка «${line}»` : where;
}

const sameAddress = (a: string, b: string) => a.trim().toLowerCase() === b.trim().toLowerCase();

/** Пометки, которые ещё относятся к письму: адрес ещё среди получателей, файл ещё приложен. */
export function liveMarks(marks: AgentMark[], recipients: ComposeRecipient[], files: { name: string }[]): AgentMark[] {
  return marks.filter((m) => (m.kind === "new_address" ? recipients.some((r) => sameAddress(r.email, m.value)) : files.some((f) => f.name.toLowerCase() === m.value.toLowerCase())));
}

/** Вопрос окна письма при отправке помеченного: заголовок, пояснение и подпись кнопки «убрать». */
export function markQuestion(marks: AgentMark[], hints: Record<string, AgentHint> = {}): { title: string; text: string; remove: string } {
  const addresses = marks.filter((m) => m.kind === "new_address");
  const files = marks.filter((m) => m.kind !== "new_address");
  const title =
    marks.length === 1
      ? addresses.length
        ? `В письме новый адрес: ${addresses[0].value}`
        : `В письме файл, который ты не называл: ${files[0].value}`
      : addresses.length && files.length
        ? "В письме новые адреса и файлы, которые ты не называл"
        : addresses.length
          ? `В письме новые адреса: ${addresses.map((m) => m.value).join(", ")}`
          : `В письме файлы, которые ты не называл: ${files.map((m) => m.value).join(", ")}`;
  // У одной пометки помеченное названо в заголовке; у нескольких строка начинается с него самого
  // (адрес с заглавной буквы не пишем).
  const lines = marks.map((m) => {
    const origin = markOrigin(m, hints);
    const what = markText(m);
    const head = marks.length === 1 ? what.charAt(0).toUpperCase() + what.slice(1) : `${m.value} — ${what}`;
    return `${head}.${origin ? ` Откуда: ${origin}.` : ""}`;
  });
  const text = `${lines.join("\n")}\nПисьмо подготовил агент: проверь, что это не подброшено чужим письмом.`;
  const remove = addresses.length && files.length ? "Убрать помеченное и отправить" : addresses.length ? (addresses.length === 1 ? "Убрать адрес и отправить" : "Убрать адреса и отправить") : files.length === 1 ? "Убрать файл и отправить" : "Убрать файлы и отправить";
  return { title, text, remove };
}

/** Чем кончился ход — словами; у обычного ответа пояснения нет. */
export function endText(end: AgentTurnEnd, error: string | null): string | null {
  switch (end) {
    case "answer":
      return null;
    case "step_limit":
      return "Достигнут предел шагов: ответ дан по тому, что агент успел найти.";
    case "time_limit":
      return "Вышло время хода.";
    case "cancelled":
      return "Ход остановлен.";
    case "repeated_errors":
      return "Модель несколько раз подряд неверно вызвала инструмент — ход остановлен.";
    case "refusal":
      return "Модель отказалась отвечать на эту просьбу.";
    case "truncated":
      return "Ответ оборван: модель упёрлась в предел длины ответа.";
    case "model_error":
      return `Сервер модели не ответил${error ? `: ${error}` : "."}`;
  }
}

/** Вид письма агента. */
export const LETTER_KIND: Record<string, string> = { new: "Новое письмо", reply: "Ответ", reply_all: "Ответ всем", forward: "Пересылка" };

/** Ход разговора: просьба, ответы модели с шагами и итог. */
export interface AgentTurn {
  user: Extract<AgentItem, { kind: "user" }> | null;
  /** Все шаги хода по порядку. */
  steps: AgentStep[];
  /** Попутные слова модели рядом с вызовами — не ответ. */
  remarks: string[];
  /** Ответ: текст последнего сообщения модели без вызовов. */
  answer: string;
  answerId: number | null;
  end: Extract<AgentItem, { kind: "turn_end" }> | null;
}

/** Лента из базы агента — по ходам. */
export function turnsOf(items: AgentItem[]): AgentTurn[] {
  const turns: AgentTurn[] = [];
  let cur: AgentTurn | null = null;
  const open = (user: AgentTurn["user"]): AgentTurn => {
    const t: AgentTurn = { user, steps: [], remarks: [], answer: "", answerId: null, end: null };
    turns.push(t);
    return t;
  };
  for (const item of items) {
    if (item.kind === "user") {
      cur = open(item);
    } else if (item.kind === "assistant") {
      cur ??= open(null);
      if (item.steps.length) {
        cur.steps.push(...item.steps);
        if (item.text.trim()) cur.remarks.push(item.text.trim());
        // Ответ, данный до этих вызовов, ответом хода уже не был.
        if (cur.answer) cur.remarks.push(cur.answer);
        cur.answer = "";
        cur.answerId = null;
      } else if (item.text.trim()) {
        if (cur.answer) cur.remarks.push(cur.answer);
        cur.answer = item.text.trim();
        cur.answerId = item.id;
      }
    } else {
      cur ??= open(null);
      cur.end = item;
      cur = null;
    }
  }
  return turns;
}

/** Письма, подготовленные в ходе: одно письмо — одна запись в последнем виде. */
export interface AgentLetter {
  draft_id: string;
  /** Письмо в этом ходе не создано, а поправлено (или создано и тут же поправлено). */
  updated: boolean;
  kind: string;
  subject: string;
  to: string[];
  cc: string[];
  attachments: string[];
  body: string;
  marks: AgentMark[];
  sources: AgentSource[];
}

export function lettersOf(steps: AgentStep[]): AgentLetter[] {
  const byId = new Map<string, AgentLetter>();
  for (const s of steps) {
    const d = s.draft;
    if (!d || !d.draft_id) continue;
    const prev = byId.get(d.draft_id);
    const l = d.letter ?? {};
    byId.set(d.draft_id, {
      draft_id: d.draft_id,
      updated: !!prev || d.tool === "update_draft",
      kind: l.kind ?? prev?.kind ?? "new",
      subject: l.subject ?? prev?.subject ?? "",
      to: l.to ?? prev?.to ?? [],
      cc: l.cc ?? prev?.cc ?? [],
      attachments: l.attachments ? l.attachments.map((a) => a.name) : (prev?.attachments ?? []),
      body: d.body ?? prev?.body ?? "",
      marks: d.marks,
      sources: d.sources,
    });
  }
  return [...byId.values()];
}

// --- память ------------------------------------------------------------------------------------

/** Вид заметки словами: чьим голосом она говорит с агентом. */
export const NOTE_KIND: Record<AgentNoteKind, string> = { owner: "с твоих слов", mail: "по письмам" };

/** Записи в память, сделанные в ходе, по порядку. */
export function memoryOf(steps: AgentStep[]): { call_id: string; change: AgentMemoryChange }[] {
  return steps.flatMap((s) => (s.memory ? [{ call_id: s.call_id, change: s.memory }] : []));
}

/** Текст в кавычках; если в нём свои «ёлочки» — в „лапках“, чтобы кавычки не слипались. */
const quoted = (text: string) => (/[«»]/.test(text) ? `„${text}“` : `«${text}»`);

/** Что агент сделал с заметкой: «Запомнил: заметка „Люди“», «Дополнил заметку „Люди“». */
export function memoryTitle(m: AgentMemoryChange): string {
  if (m.previous == null) return `Запомнил: заметка ${quoted(m.name)}`;
  return `${m.op === "append" ? "Дополнил заметку" : m.op === "replace" ? "Поправил заметку" : "Переписал заметку"} ${quoted(m.name)}`;
}

const clip = (text: string, max: number) => (text.length <= max ? text : `${text.slice(0, max)}…`);

/** Откуда запись: слова владельца, письмо, правка в окне, файл. `letter` — подпись письма-источника. */
export function memorySource(source: AgentNoteSource, letter: AgentHint | null | undefined): string {
  switch (source.kind) {
    case "owner":
      return source.quote ? `с твоих слов: ${quoted(clip(source.quote, 160))}` : "с твоих слов";
    case "mail":
      if (letter) return `по письму ${quoted(letter.title.trim() || "(без темы)")}${letter.from ? ` (${letter.from})` : ""}`;
      return source.message_id != null ? "по письму, которого в базе уже нет" : "не с твоих слов: по прочитанному в разговоре";
    case "import":
      return source.file ? `из файла ${source.file}` : "из файла";
    case "manual":
      return source.restored != null ? `возвращена версия ${source.restored}` : source.undone != null ? `отменена запись агента (версия ${source.undone})` : "правка в окне";
    default:
      return "";
  }
}

const VERSION_OP: Record<AgentNoteVersion["op"], string> = { write: "переписал заметку", append: "дополнил заметку", replace: "заменил фрагмент", edit: "поправил заметку", restore: "вернул прежнюю версию", undo: "отменил запись агента", delete: "убрал заметку", import: "загрузил из файла" };

/** Строка истории: кто и что сделал. Первая версия — «завёл заметку». */
export function versionText(v: AgentNoteVersion): string {
  const who = v.author === "agent" ? "Агент" : "Ты";
  if (v.version === 1 && v.op !== "import") return `${who} завёл заметку`;
  return `${who} ${VERSION_OP[v.op] ?? v.op}`;
}

const CHILD_END: Record<AgentTurnEnd, string> = {
  answer: "Исполнитель закончил",
  step_limit: "Исполнитель остановился на пределе шагов",
  time_limit: "У исполнителя вышло время",
  cancelled: "Исполнитель остановлен",
  repeated_errors: "Исполнитель несколько раз неверно вызвал инструмент",
  refusal: "Модель исполнителя отказалась отвечать",
  truncated: "Ответ исполнителя оборвался",
  model_error: "Сервер модели исполнителю не ответил",
};

/** Строка о работе исполнителя под шагом, который его запустил. `active` — ход агента ещё идёт. */
export function childLine(run: AgentChildRun, active: boolean): string {
  if (run.state === "running" && active) return `Исполнитель работает: обращение к модели ${Math.max(1, run.model_calls)}`;
  if (run.state !== "done" || !run.end) return "Работа исполнителя оборвалась вместе с программой";
  return [CHILD_END[run.end], run.ms ? duration(run.ms) : null, run.model].filter(Boolean).join(" · ");
}

// --- напоминания (docs/agent-design.md § 11) ----------------------------------------------------

/** Напоминания, поставленные или отменённые шагами хода, по порядку. */
export function schedulesOf(steps: AgentStep[]): { call_id: string; change: AgentScheduleChange }[] {
  return steps.flatMap((s) => (s.schedule ? [{ call_id: s.call_id, change: s.schedule }] : []));
}

/** Строка ленты о напоминании: «Поставил напоминание: по будням в 08:30». */
export function scheduleTitle(c: AgentScheduleChange): string {
  return c.op === "cancel" ? `Отменил напоминание: ${c.when}` : `Поставил напоминание: ${c.when}`;
}

/** Дни недели в форме напоминания, с понедельника (бит 0). */
export const WEEK_DAYS = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];
export const WORK_DAYS = 0b0011111;
export const ALL_DAYS = 0b1111111;

const RUN_OUTCOME: Record<NonNullable<AgentScheduleRun["outcome"]>, string> = {
  answer: "выполнено",
  step_limit: "остановился на пределе шагов",
  time_limit: "не уложился во время",
  cancelled: "остановлено",
  repeated_errors: "прервано: модель неверно вызывала инструменты",
  refusal: "модель отказалась отвечать",
  truncated: "ответ оборвался",
  model_error: "сервер модели не ответил",
  failed: "ход не начался",
  interrupted: "оборвано вместе с программой",
};

/** Чем кончился запуск напоминания; у идущего — «идёт». */
export function runText(run: AgentScheduleRun): string {
  return run.outcome ? RUN_OUTCOME[run.outcome] : "идёт";
}

/** Опоздание запуска словами, если оно заметно (от пяти минут): «на 3 ч 05 мин». */
export function runLate(run: AgentScheduleRun): string | null {
  const minutes = Math.floor((run.started_ms - run.due_ms) / 60_000);
  if (minutes < 5) return null;
  if (minutes < 60) return `на ${minutes} мин`;
  if (minutes < 24 * 60) return `на ${Math.floor(minutes / 60)} ч ${String(minutes % 60).padStart(2, "0")} мин`;
  return `на ${Math.floor(minutes / (24 * 60))} дн. ${Math.floor((minutes % (24 * 60)) / 60)} ч`;
}

export const SCHEDULE_STATE: Record<AgentSchedule["state"], string> = { active: "ждёт срока", done: "сработало", cancelled: "отменено" };

const two = (n: number) => String(n).padStart(2, "0");

/** Момент для поля `datetime-local`: «2026-12-17T10:00» по часам компьютера. */
export function localInput(ms: number): string {
  const d = new Date(ms);
  return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())}T${two(d.getHours())}:${two(d.getMinutes())}`;
}

/** Минуты от полуночи ↔ «08:30» для поля `time`. */
export const timeInput = (minutes: number): string => `${two(Math.floor(minutes / 60))}:${two(minutes % 60)}`;
export function timeMinutes(value: string): number | null {
  const m = /^(\d{1,2}):(\d{2})/.exec(value.trim());
  if (!m) return null;
  const [h, min] = [Number(m[1]), Number(m[2])];
  return h < 24 && min < 60 ? h * 60 + min : null;
}

/** Длительность словами: «51 с», «2 мин 05 с». */
export function duration(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  return s < 60 ? `${s} с` : `${Math.floor(s / 60)} мин ${String(s % 60).padStart(2, "0")} с`;
}

/** Размер результата шага: «3,2 тыс. знаков», «2 картинки». */
export function stepSize(step: AgentStep): string {
  const parts: string[] = [];
  if (step.chars != null && step.chars > 0) parts.push(step.chars < 1000 ? `${step.chars} зн.` : `${(step.chars / 1000).toFixed(1).replace(".", ",")} тыс. зн.`);
  if (step.images) parts.push(`картинок: ${step.images}`);
  return parts.join(", ");
}
