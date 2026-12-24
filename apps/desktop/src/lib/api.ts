import { Channel, invoke } from "@tauri-apps/api/core";
import { emitTo, listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";

export interface AccountInfo {
  host: string;
  user: string;
  db_path: string;
}

export interface Folder {
  folder_pk: number;
  parent_pk: number | null;
  name: string;
  distinguished: string | null;
  total: number;
  unread: number;
  is_mail: boolean;
}

export interface Conversation {
  conversation_pk: number;
  topic: string | null;
  participants: string[];
  item_count: number;
  unread_count: number;
  /** Писем беседы во всех папках; письма из «Удалённых» считаются только в самих «Удалённых» (п. 64). */
  total_count: number;
  last_received_ms: number | null;
  has_attachments: boolean;
  /** В беседе есть письмо с флагом (в любой папке, кроме «Удалённых», — как и `total_count`). */
  has_flagged: boolean;
  /** Начало текста самого свежего письма беседы в этой папке (третья строка); нет у заглушки беседы, открытой из поиска. */
  preview?: string | null;
  /** Последнее действие с самым свежим письмом беседы в папке: 102 ответ, 103 ответ всем, 104 пересылка. */
  last_verb?: number | null;
  /** Вид самого свежего элемента беседы в папке; нет у заглушки беседы, открытой из поиска. */
  kind?: ItemKind;
}

/** Вид элемента папки (см. `aiowa_core::ItemKind`): в «Удалённых» рядом с письмами лежат контакты и встречи. */
export type ItemKind = "mail" | "draft" | "contact" | "appointment" | "task" | "note" | "other";

/**
 * Не почтовый элемент — контакт, встреча, задача, заметка: только печать и удаление, тело не
 * загружается (п. 14 обкатки). Прочее (`IPM.Document`, `IPM.Activity`) читается, помечается и
 * переносится как письмо, но без ответа и пересылки.
 */
export function isNonMail(kind: ItemKind | null | undefined): boolean {
  return kind === "contact" || kind === "appointment" || kind === "task" || kind === "note";
}

/** Подпись вида для не почтовых элементов и черновиков; у письма — null. */
export function itemKindLabel(kind: ItemKind | null | undefined): string | null {
  switch (kind) {
    case "draft":
      return "Черновик";
    case "contact":
      return "Контакт";
    case "appointment":
      return "Встреча";
    case "task":
      return "Задача";
    case "note":
      return "Заметка";
    case "other":
      return "Элемент";
    default:
      return null;
  }
}

/** Вид по классу элемента, как считает хранилище (для карточки письма). */
export function itemKindOf(itemClass: string | null | undefined, isDraft: boolean): ItemKind {
  const c = (itemClass ?? "IPM.Note").toLowerCase();
  if (c.startsWith("ipm.contact") || c.startsWith("ipm.distlist")) return "contact";
  if (c.startsWith("ipm.appointment")) return "appointment";
  // Только сама задача: IPM.TaskRequest* (поручение и ответы на него) — письмо.
  if (c === "ipm.task" || c.startsWith("ipm.task.")) return "task";
  if (c.startsWith("ipm.stickynote")) return "note";
  if (c.startsWith("ipm.activity") || c.startsWith("ipm.document")) return "other";
  return isDraft ? "draft" : "mail";
}

/** Код последнего действия с письмом (PR_LAST_VERB_EXECUTED): ответ, ответ всем, пересылка. */
export const LAST_VERB = { replied: 102, repliedAll: 103, forwarded: 104 } as const;

/** Подпись плашки «Вы ответили / переслали это сообщение» по коду; null — действия не было. */
export function lastVerbText(code: number | null | undefined): string | null {
  switch (code) {
    case LAST_VERB.replied:
      return "Вы ответили на это сообщение";
    case LAST_VERB.repliedAll:
      return "Вы ответили всем на это сообщение";
    case LAST_VERB.forwarded:
      return "Вы переслали это сообщение";
    default:
      return null;
  }
}

export interface Recipient {
  kind: number;
  name: string | null;
  email: string | null;
}

/** Участник письма без вида: адрес из Reply-To. */
export interface Participant {
  name: string | null;
  email: string | null;
}

export interface Attachment {
  attachment_pk: number;
  name: string | null;
  content_type: string | null;
  size: number | null;
  is_inline: boolean;
  /** Файл вложения реально лежит в кэше на диске. */
  cached: boolean;
  /** Content-ID инлайнового вложения; у обычных файлов null. */
  content_id: string | null;
}

export interface Message {
  item_pk: number;
  folder_pk: number;
  folder_name: string | null;
  subject: string | null;
  from_name: string | null;
  from_email: string | null;
  display_to: string | null;
  received_ms: number | null;
  sent_ms: number | null;
  is_read: boolean;
  is_flagged: boolean;
  is_draft: boolean;
  has_attachments: boolean;
  importance: string | null;
  preview: string | null;
  /** Последнее действие с письмом (102 ответ, 103 ответ всем, 104 пересылка) и когда оно было. */
  last_verb?: number | null;
  last_verb_ms?: number | null;
  body_state: number;
  body_html: string | null;
  /**
   * Тёмная палитра тела: цвета письма в `body_html` — `var(--aiowa-<метка>-dN, исходный)`, N-й цвет
   * здесь (`mail_dark.rs`). Нет у старого бэкенда — письмо показывается только на светлом листе.
   */
  dark_colors?: string[] | null;
  /**
   * Метка имён переменных палитры в `body_html`: 16 шестнадцатеричных цифр, новая на каждую сборку
   * письма, чтобы письмо не могло объявить переменную палитры само. Нет — только светлый лист.
   */
  dark_tag?: string | null;
  body_is_text: boolean;
  is_truncated: boolean;
  recipients: Recipient[];
  attachments: Attachment[];
  /**
   * Класс элемента Exchange (IPM.Note, IPM.Schedule.Meeting.Request, …Canceled, …Resp.Pos/Neg/Tent):
   * по нему карточка узнаёт приглашение, отмену или ответ на встречу. Может отсутствовать в старом ответе.
   */
  item_class?: string | null;
  /**
   * Адреса Reply-To, если заголовок есть и отличается от From: ответ уходит сюда, карточка
   * показывает «Ответ на: …». Может отсутствовать в старом ответе.
   */
  reply_to?: Participant[] | null;
}

/** Ключ состояния письма в беседе (без тел и картинок): для сравнения после синхронизации. */
export interface MessageKey {
  item_pk: number;
  body_state: number;
  is_read: boolean;
  /** Вложений с файлом в кэше по базе. */
  cached: number;
  /** Флаг; поле может отсутствовать в старом ответе — тогда в ключе не участвует. */
  is_flagged?: boolean;
}

export interface SearchHit {
  item_pk: number;
  conversation_pk: number | null;
  subject: string | null;
  from_name: string | null;
  from_email: string | null;
  received_ms: number | null;
  folder_pk?: number;
  folder_name: string | null;
  snippet: string;
  attachment_name: string | null;
  /** Начало текста письма: показывается, когда фрагмента с совпадениями нет. */
  preview?: string | null;
  /** У письма есть вложения: строка рисует скрепку. */
  has_attachments: boolean;
  /** Адресаты своего письма (п. 54): строка называет их вместо владельца ящика; у чужих писем пусто. */
  to?: string[];
}

/** Другой вариант условия: чем заменить его текст в запросе. */
export interface SearchChipOption {
  label: string;
  operator: string;
}

/**
 * Условие, понятое из слов запроса на обычном языке («от диспетчера» → «от: Диспетчерская
 * служба»): подпись, место в запросе (индексы строки) и оператор, которым этот текст можно
 * заменить. Правка чипа — правка текста запроса.
 */
export interface SearchChip {
  kind: "from" | "to" | "with" | "period" | "attachment" | "folder" | "unread" | "flagged" | "subject";
  label: string;
  start: number;
  end: number;
  operator: string;
  options: SearchChipOption[];
  note: string | null;
}

/** Итог поиска: письма и то, как понят запрос (`SearchDto` в src-tauri/src/search.rs). */
export interface SearchResult {
  hits: SearchHit[];
  chips: SearchChip[];
  /** Запрос операторами: во что превратилась фраза. */
  canonical: string;
  /** Слова, которые разбор не понял: повод позвать модель. */
  unknown: string[];
  /** Столько первых писем найдено по самому запросу; остальные — по ослабленному условию. */
  strict: number;
  relaxed_note: string | null;
}

/** Запрос, доведённый моделью: операторами, подписями условий и выдачей по нему. */
export interface SearchRefined {
  operators: string;
  labels: string[];
  result: SearchResult;
  ms: number;
  cached: boolean;
}

/** Как понят запрос, по которому показаны письма (чипы над результатами поиска). */
export interface SearchInfo {
  /** Запрос, как он ушёл в поиск: места чипов — в нём. */
  query: string;
  chips: SearchChip[];
  /** Тот же запрос операторами. */
  canonical: string;
  /** Столько первых писем найдено по самому запросу; дальше — по ослабленному условию. */
  strict: number;
  relaxedNote: string | null;
}

/**
 * Доводка запроса моделью: идёт; предлагает другой разбор; уже применена (по запросу как он
 * набран ничего не нашлось); не удалась.
 */
export type SearchRefineState = { state: "running" } | { state: "offer" | "applied"; data: SearchRefined } | { state: "error"; text: string };

/** Что из ИИ доступно поиску: доводка запроса и «Кратко по найденному». */
export interface SearchAiStatus {
  refine: AiAdviceStatus;
  digest: AiAdviceStatus;
}

export interface DigestRequest {
  request_id: string;
  query: string;
  /** Письма выдачи в порядке показа: модель читает первые двадцать. */
  item_pks: number[];
  total: number;
}

export type DigestEvent =
  | { type: "progress"; done: number; total: number }
  | { type: "context"; messages: AdviceRef[]; truncated: boolean; chars: number; first_ms: number | null; last_ms: number | null; senders: number }
  | { type: "text"; text: string }
  | { type: "done"; stop: string; cited: number[]; input_tokens: number | null; output_tokens: number | null; ms: number };

export interface DigestPreview {
  system: string;
  user: string;
  chars: number;
  truncated: boolean;
  read: number;
}

/** Этап синхронизации; совпадает с `StageDto` в src-tauri/src/sync.rs. */
export type SyncStage = "login" | "hierarchy" | "recent" | "items" | "bodies" | "attachments";

export interface SyncReport {
  folders_synced: number;
  items_created: number;
  items_updated: number;
  items_deleted: number;
  bodies_fetched: number;
  bodies_failed: number;
  attachments_fetched: number;
  attachments_failed: number;
  elapsed_ms: number;
}

/** Состояние синхронизации: то же приходит событием `sync-progress` и ответом `sync_status`. */
export interface SyncStatus {
  running: boolean;
  cancelling: boolean;
  stage: SyncStage | null;
  folder: string | null;
  done: number;
  total: number | null;
  items_processed: number;
  folders_done: number;
  started_ms: number | null;
  last_ok_ms: number | null;
  last_error: string | null;
  warnings: string[];
  warnings_total: number;
  last_report: SyncReport | null;
}

/** Отказ по одному письму в команде записи; текст уже по-русски для показа пользователю. */
export interface WriteFailure {
  item_pk: number;
  message: string;
}

/** Итог команды записи: сколько писем обработано и какие отказали (по ним локальное изменение уже откачено). */
export interface WriteReport {
  done: number;
  failed: WriteFailure[];
}

/** Событие `items-changed`: какие беседы и папки затронуты записью (локально и на сервере). */
export interface ItemsChanged {
  conversation_pks: number[];
  folder_pks: number[];
}

/**
 * Событие `write-failed`: сервер отказал по отложенному действию, когда окно отмены уже закрыто.
 * `message` — текст по-русски для показа, `item_pks` — письма, по которым локальное изменение откачено.
 */
export interface WriteFailed {
  message: string;
  item_pks: number[];
}

/** Действие с окном отмены: удаление в «Удалённые», перенос, архив. */
export type StageAction = "delete" | "move" | "archive";

/**
 * Итог `items_stage`: локально уже применено, сервер ждёт до `undo_until_ms` (миллисекунды эпохи);
 * до этого срока `items_undo(stage_id)` откатывает, после — бэкенд сам отправляет на сервер.
 */
export interface StagedDto {
  stage_id: string;
  done: number;
  failed: WriteFailure[];
  undo_until_ms: number;
}

// --- композер: новое письмо, ответ, ответ всем, пересылка ---------------------

export type ComposeKind = "new" | "reply" | "reply_all" | "forward";

/** Получатель исходящего письма (в отличие от `Recipient` входящего — без вида, адрес обязателен). */
export interface ComposeRecipient {
  name: string | null;
  email: string;
}

export interface SignatureDto {
  html: string;
  auto_add: boolean;
}

/** Вложение черновика, уже лежащее на сервере (compose_open_draft). */
export interface DraftAttachment {
  /** Запись в локальной базе; null, если черновик известен только с сервера. */
  attachment_pk: number | null;
  /** Серверный AttachmentId — им вложение убирается (removed_attachment_ids). */
  server_id: string;
  name: string | null;
  size: number | null;
  content_type: string | null;
}

/** Запись вложения в локальной базе: ею оно открывается как вложение письма (окно просмотра или системное приложение). */
export interface StoredAttachment {
  item_pk: number;
  attachment_pk: number;
}

/** Открытый черновик в заготовке композера: откуда он и какие вложения уже на сервере. */
export interface DraftInfo {
  item_pk: number | null;
  server_id: string;
  change_key?: string | null;
  attachments: DraftAttachment[];
  /** Тело черновика, если бэкенд положил его сюда, а не в `ComposeContext.body_html`. */
  body_html?: string | null;
  bcc?: ComposeRecipient[];
  /**
   * Инлайновые картинки тела из кэша для показа в редакторе: нормализованный cid (normalizeCid) →
   * адрес aiowa-att. Тело хранит `cid:`; адрес подставляется только для показа.
   */
  inline_images?: Record<string, string>;
}

/** Ссылка на черновик на сервере после compose_autosave; item_pk — локальная запись, если она уже есть. */
export interface DraftRef {
  server_id: string;
  change_key: string | null;
  item_pk: number | null;
}

/** Человек из шапки вложенного письма. */
export interface EmbeddedPerson {
  name: string | null;
  email: string | null;
}

/** Вложенное письмо .eml для показа в окне (attachment_message, п. 30). */
export interface EmbeddedMessage {
  subject: string | null;
  from: EmbeddedPerson[];
  to: EmbeddedPerson[];
  cc: EmbeddedPerson[];
  date_ms: number | null;
  /** Очищенный HTML с тёмными тонами, как у писем; картинки текста — data:. */
  body_html: string | null;
  dark_colors: string[] | null;
  dark_tag: string | null;
  /** Вложения письма; index — номер для attachmentMessagePart и attachmentPartWindow. */
  attachments: { index: number; name: string | null; content_type: string | null; size: number }[];
}

/**
 * Итог «Развернуть» в ответе или пересылке (compose_expand_quote): черновик на сервере и его тело
 * вместе с цитатой сервера. body_html null — черновик сохранён, а тело не получено (причина в message).
 */
export interface ExpandedQuote {
  draft: DraftRef;
  body_html: string | null;
  /** Файловые вложения черновика: при пересылке — вложения исходного письма. */
  attachments: DraftAttachment[];
  /** Картинки цитаты для показа в редакторе: нормализованный cid → адрес из кэша. */
  inline_images: Record<string, string>;
  message: string | null;
}

/** Заготовка композера от бэкенда: получатели и тема уже подобраны по виду письма. */
/** Ход загрузки вложений на сервер (п. 39 обкатки): байты файлов, отданные на отправку, и их сумма. */
export interface UploadProgress {
  sent: number;
  total: number;
}

/** Канал, по которому бэкенд сообщает о ходе загрузки вложений во время отправки и сохранения. */
function uploadChannel(cb?: (p: UploadProgress) => void): Channel<UploadProgress> {
  const ch = new Channel<UploadProgress>();
  if (cb) ch.onmessage = cb;
  return ch;
}

/** Важность письма, как её называет Exchange. */
export type Importance = "Low" | "Normal" | "High";

export interface ComposeContext {
  kind: ComposeKind;
  reference_item_pk: number | null;
  to: ComposeRecipient[];
  cc: ComposeRecipient[];
  subject: string;
  /** Исходное письмо для ответа/пересылки; у нового письма null. */
  original: Message | null;
  own_addresses: string[];
  signature: SignatureDto;
  /** Скрытые получатели: только у открытого черновика. */
  bcc?: ComposeRecipient[];
  /** Тело открытого черновика (HTML); у новой заготовки отсутствует — тело строится из подписи. */
  body_html?: string | null;
  /** Открыт существующий черновик (compose_open_draft); у новой заготовки отсутствует. */
  draft?: DraftInfo | null;
  /** Восстановленный локальный черновик (окно собрало заготовку из него): его id, файлы и черновик на сервере. */
  restore?: LocalDraft | null;
  /**
   * Вложения черновика на сервере у восстановленного письма, если окно их перечитало
   * (compose_draft_attachments): письмо, перенесённое в отдельное окно, показывает и уже приложенные файлы.
   */
  restore_files?: DraftAttachment[] | null;
  /** Важность письма (п. 35 обкатки): у открытого черновика — его собственная. Нет у старого бэкенда — обычная. */
  importance?: Importance;
}

export interface ComposeRequest {
  kind: ComposeKind;
  reference_item_pk: number | null;
  to: ComposeRecipient[];
  cc: ComposeRecipient[];
  bcc: ComposeRecipient[];
  subject: string;
  body_html: string;
  /** Пути файлов-вложений. */
  attachments: string[];
  /**
   * Черновик уже на сервере (автосохранение или открытый из «Черновиков»): отправка идёт по нему —
   * update_draft → add_attachments для новых файлов → delete_attachments → send_draft.
   */
  draft_server_id?: string | null;
  /** Серверные вложения черновика, убранные в композере (AttachmentId). */
  removed_attachment_ids?: string[];
  /** Локальный черновик этого композера: после отправки бэкенд убирает его сам. */
  local_draft_id?: string | null;
  /** Продолжить без цитаты: оригинала больше нет (ошибка с `original_gone`). */
  without_quote?: boolean;
  /** Важность, выбранная в композере: уходит с письмом и пишется в черновик. */
  importance?: Importance;
  /** Картинки, вставленные в текст письма: копия в данных приложения и Content-ID, которым на неё ссылается тело. */
  inline_images?: { cid: string; path: string }[];
  /**
   * Вложения исходного письма, убранные из пересылки (п. 42 обкатки): номера вложений в базе. Сервер
   * копирует их в черновик сам, бэкенд убирает их после создания черновика.
   */
  removed_original?: number[];
}

/**
 * Локальный черновик композера (`local_drafts` в базе): текст письма, переживающий падение и
 * закрытие окна при любой связи. Окно пишет его через compose_local_save раз в одну-две секунды.
 */
export interface LocalDraft {
  draft_id: string;
  kind: ComposeKind;
  reference_item_pk: number | null;
  draft_server_id: string | null;
  subject: string;
  to: ComposeRecipient[];
  cc: ComposeRecipient[];
  bcc: ComposeRecipient[];
  body_html: string;
  attachments: PickedFile[];
  removed_attachment_ids: string[];
  /** Важность письма; у черновика, записанного до 0.2.11, поля нет — обычная. */
  importance?: Importance;
  /** Вложения исходного письма, убранные из пересылки (п. 42); у старых записей поля нет. */
  removed_original?: number[];
  /**
   * Кто подготовил письмо: нет или пусто — автор; `mcp-new:<клиент>` — агент через MCP-сервер,
   * в окне письмо ещё не открывали (в теле один его текст); `mcp:<клиент>` — оно же после открытия.
   */
  origin?: string;
  /** Когда письмо записано впервые; у записей окна поля нет. */
  created_ms?: number;
  updated_ms: number;
}

const AGENT_NEW = "mcp-new:";
/** Сколько раз окно пересобирает редактор, если агент правит письмо в тот самый миг, когда его открывают. */
const CLAIM_TRIES = 3;

/** Имя агента, подготовившего письмо через MCP-сервер; null — письмо своё. */
export function draftAgent(d: { origin?: string | null } | null | undefined): string | null {
  const m = /^mcp(?:-new)?:(.*)$/.exec(d?.origin ?? "");
  return m ? m[1].trim() || "без имени" : null;
}

/** Письмо агента, которое в окне ещё не открывали, агент после подготовки поправил (update_draft). */
export function draftAgentEdited(d: LocalDraft | null | undefined): boolean {
  return !!d?.origin?.startsWith(AGENT_NEW) && d.created_ms != null && d.updated_ms > d.created_ms;
}

/** Отказ команд композера (compose_send, compose_save_draft, compose_autosave): текст и подсказки окну. */
export interface ComposeFail {
  message: string;
  /** Повтор того же действия может помочь. */
  retry: boolean;
  /** Причина — связь, а не отказ сервера: автосохранение повторится само. */
  network: boolean;
  /** Оригинала ответа или пересылки нет: цитату не собрать, можно продолжить без неё. */
  original_gone?: boolean;
}

function isComposeFail(e: unknown): e is ComposeFail {
  return !!e && typeof e === "object" && "message" in e && "retry" in e && "network" in e;
}

/** Стоит ли предлагать «Повторить» по ошибке команды композера; строки без признаков — да, как раньше. */
export function failRetryable(e: unknown): boolean {
  return isComposeFail(e) ? e.retry : true;
}

/** Ошибка команды композера: оригинала ответа или пересылки больше нет, цитату не собрать. */
export function failOriginalGone(e: unknown): boolean {
  return isComposeFail(e) ? e.original_gone === true : false;
}

/** Ошибка команды композера из-за связи (сервер недоступен, обрыв, таймаут). */
export function failNetwork(e: unknown): boolean {
  return isComposeFail(e) ? e.network : false;
}

/** Ответ attachment_preview_url: адрес файла в кэше по протоколу aiowa-att и годится ли тип для показа в окне. */
export interface PreviewDto {
  url: string;
  content_type: string | null;
  previewable: boolean;
  /** Почему предпросмотра нет: тип окно не показывает или файл больше лимита; null — показывать можно. */
  reason?: "unsupported_type" | "too_large" | null;
  /** Можно ли открыть системным приложением; исполняемые типы — только «Сохранить как…». */
  openable?: boolean;
  name: string | null;
  size: number | null;
}

/**
 * Итог отправки или сохранения черновика: если не ушло, но черновик остался на сервере — draft_saved;
 * message — текст для пользователя. maybe_sent — ответа на SendItem нет (таймаут, обрыв связи): письмо
 * могло уйти, повтор дал бы дубль адресатам.
 */
export interface SendReport {
  sent: boolean;
  draft_saved: boolean;
  maybe_sent: boolean;
  message: string | null;
  /** Черновик на сервере, если он остался или сохранён: композер продолжает с ним, а не создаёт второй. */
  draft?: DraftRef | null;
  /** Файловые вложения черновика на сервере, если этот вызов их менял (null — не менял или не перечитаны). */
  attachments?: DraftAttachment[] | null;
  /** Файлы запроса (пути), которые уже лежат в черновике на сервере: локальными они больше не считаются. */
  placed?: string[];
}

export interface RecipientSuggestion {
  name: string | null;
  email: string;
  weight: number;
}

/** Человек в подсказках поиска (раздел «От»): из переписки в базе или из справочника организации. */
export interface SuggestPerson {
  name: string | null;
  email: string;
  source: "local" | "directory";
  /** Должность и отдел из справочника, если есть. */
  title?: string | null;
}

// --- справочник организации ----------------------------------------------------------------
// Бэкенд ищет сначала в кэше справочника (локальная база), затем на сервере (FindPeople, при отказе —
// ResolveNames) и складывает найденное в кэш. Поля, которых справочник не дал, приходят null или
// отсутствуют вовсе: окно не полагается ни на одно из них, кроме адреса.

/** Вид записи справочника: почтовый ящик, список рассылки, контакт, переговорная, прочее. */
export type DirectoryKind = "mailbox" | "list" | "contact" | "room" | "other";

export interface DirectoryPerson {
  name?: string | null;
  email?: string | null;
  kind: DirectoryKind;
  title?: string | null;
  department?: string | null;
  company?: string | null;
  office?: string | null;
  business_phone?: string | null;
  mobile_phone?: string | null;
  /** Руководитель и подчинённые из ResolveNames с полными данными; у записи поиска нет. */
  manager?: PersonRef | null;
  direct_reports?: PersonRef[];
  address?: string | null;
  notes?: string | null;
}

// --- Организация: люди адресного списка сервера с фото (org.rs) -----------------------------------
// Фоновая очередь сама загружает список людей и их фото в базу раздела; окно читает только её.

/** Адресный список сервера: из них пользователь выбирает, кого считать организацией. */
export interface OrgList {
  id: string;
  name: string;
  /** Группа сортировки сервера: 1000 — глобальный список, 1002 — все пользователи, 1010 — прочие. */
  group: number;
  /** Сколько записей в списке по словам сервера; null — ещё не спрошено или сервер не назвал. */
  total: number | null;
  /** Сколько человек списка загружено. */
  loaded: number;
}

export interface OrgStatus {
  /** Фоновая загрузка включена. */
  enabled: boolean;
  lists: OrgList[];
  /** Выбранный список. */
  list_id: string | null;
  people: number;
  with_photo: number;
  no_photo: number;
  /** У скольких фото ещё не спрашивали. */
  pending: number;
  /** Сколько записей в выбранном списке по словам сервера. */
  total: number | null;
  /** Список людей ещё загружается. */
  listing: boolean;
  listed_at: number | null;
  /** Чем занята очередь. */
  activity: "starting" | "waiting" | "working" | "idle" | "resting" | "failed" | "off";
  /** До какого времени очередь молчит после отказа сервера по нагрузке. */
  rest_until_ms: number | null;
  /** Когда записан catalog.json. */
  catalog_at: number | null;
}

export interface OrgPerson {
  email: string;
  name: string | null;
  kind: DirectoryKind;
  title: string | null;
  department: string | null;
  company: string | null;
  office: string | null;
  business_phone: string | null;
  mobile_phone: string | null;
  /** present — фото есть, absent — у человека фото нет, unknown — ещё не спрашивали. */
  photo: "present" | "absent" | "unknown";
  photo_width: number | null;
  photo_height: number | null;
  has_thumb: boolean;
}

export interface OrgPeople {
  /** Сколько человек списка подходит под запрос. */
  total: number;
  people: OrgPerson[];
}

/** Человек по ссылке из записи справочника: переход к его карточке. */
export interface PersonRef {
  name?: string | null;
  email?: string | null;
}

/** Поиск по справочнику: найденное, взято ли оно из кэша, и текст отказа сервера (кэш при отказе всё равно отдаётся). */
export interface DirectorySearch {
  people: DirectoryPerson[];
  from_cache: boolean;
  error?: string | null;
}

/** Адрес личного контакта: ключ словаря сервера (EmailAddress1…3), адрес и имя записи. */
export interface ContactEmail {
  key?: string | null;
  email: string;
  name?: string | null;
}
export interface ContactPhone {
  key?: string | null;
  number: string;
}
export interface ContactAddress {
  key?: string | null;
  street?: string | null;
  city?: string | null;
  state?: string | null;
  country?: string | null;
  postal_code?: string | null;
}
/** Личный контакт или группа, как их отдал сервер (aiowa_core::ContactItem); даты — RFC 3339. */
export interface ContactItem {
  item_id: { id: string; change_key?: string | null };
  item_class?: string | null;
  display_name?: string | null;
  file_as?: string | null;
  given_name?: string | null;
  middle_name?: string | null;
  surname?: string | null;
  nickname?: string | null;
  company?: string | null;
  job_title?: string | null;
  department?: string | null;
  office?: string | null;
  emails: ContactEmail[];
  phones: ContactPhone[];
  addresses: ContactAddress[];
  im_addresses: string[];
  birthday?: string | null;
  notes?: string | null;
  notes_is_html: boolean;
  has_photo: boolean;
  members: { name?: string | null; email?: string | null; routing_type?: string | null }[];
  modified_at?: string | null;
}
/** Личный контакт из локальной базы (docs/obkatka.md п. 8): имя для списка, первый адрес и все поля. */
export interface PersonalContact {
  contact_pk: number;
  folder_pk: number;
  name: string;
  email: string | null;
  is_group: boolean;
  /** Контакт Skype для бизнеса (п. 25): только для просмотра. */
  skype?: boolean;
  birthday_ms?: number | null;
  modified_ms?: number | null;
  item: ContactItem;
}
/**
 * Форма личного контакта (создание и правка, § 5r протокола): пустая строка — поле не заполнено.
 * Заметок нет: на этом сервере они через персоны не пишутся.
 */
export interface ContactForm {
  given_name: string;
  surname: string;
  email: string;
  business_phone: string;
  mobile_phone: string;
  home_phone: string;
  company: string;
  job_title: string;
  department: string;
  office: string;
}

const phoneOf = (c: ContactItem, key: string) => c.phones.find((p) => (p.key ?? "").toLowerCase() === key.toLowerCase())?.number ?? "";

/** Форма из контакта (правка) или пустая (новый). Адрес — `EmailAddress1`, иначе первый. */
export function contactFormOf(c?: PersonalContact | null): ContactForm {
  const i = c?.item;
  const email = i ? (i.emails.find((e) => (e.key ?? "").toLowerCase() === "emailaddress1") ?? i.emails[0])?.email ?? "" : "";
  return {
    given_name: i?.given_name ?? "",
    surname: i?.surname ?? "",
    email,
    business_phone: i ? phoneOf(i, "BusinessPhone") : "",
    mobile_phone: i ? phoneOf(i, "MobilePhone") : "",
    home_phone: i ? phoneOf(i, "HomePhone") : "",
    company: i?.company ?? "",
    job_title: i?.job_title ?? "",
    department: i?.department ?? "",
    office: i?.office ?? "",
  };
}

/**
 * Форма «Добавить в контакты» из письма или справочника: имя целиком — в «Имя» (так делает OWA),
 * остальное — что известно о человеке.
 */
export function contactFormFromPerson(p: { name?: string | null; email?: string | null; title?: string | null; department?: string | null; company?: string | null; office?: string | null; business_phone?: string | null; mobile_phone?: string | null }): ContactForm {
  const email = (p.email ?? "").trim();
  const name = (p.name ?? "").trim();
  return {
    ...contactFormOf(null),
    given_name: name && name.toLowerCase() !== email.toLowerCase() ? name : "",
    email,
    company: p.company ?? "",
    job_title: p.title ?? "",
    department: p.department ?? "",
    office: p.office ?? "",
    business_phone: p.business_phone ?? "",
    mobile_phone: p.mobile_phone ?? "",
  };
}

export interface ContactFolder {
  folder_pk: number;
  name: string;
  distinguished?: string | null;
  contacts: number;
  total_count: number;
  last_synced_ms?: number | null;
  sync_complete: boolean;
}
export interface ContactsStatus {
  total: number;
  folders: ContactFolder[];
}

/** Переписка с адресом по локальной базе: писем от него, писем ему и время последнего. */
export interface ContactLocal {
  messages_from: number;
  messages_to: number;
  last_ms?: number | null;
}

/** Карточка контакта: запись справочника (null — не нашлась), из кэша ли она, отказ сервера и переписка. */
export interface ContactCard {
  person: DirectoryPerson | null;
  from_cache: boolean;
  error?: string | null;
  local?: ContactLocal | null;
  /** Фото из справочника как data:-адрес; null — фото нет или ещё не запрашивалось. */
  photo_url?: string | null;
}

/** Запись справочника — список рассылки: его можно развернуть в участников. */
export function isDirectoryList(p: Pick<DirectoryPerson, "kind"> | null | undefined): boolean {
  return p?.kind === "list";
}

export interface PickedFile {
  path: string;
  name: string;
  size: number;
  /** Картинка, вставленная в текст письма (п. 40 обкатки): её Content-ID. У файла из списка вложений поля нет. */
  cid?: string;
}

// --- календарь ------------------------------------------------------------------------------
// Миллисекунды — UTC; окно само переводит их в местное время. У событий «весь день» границы —
// полуночи в поясе организатора (сервер их не нормализует), поэтому день показа — местная дата
// ближайшей полуночи к границе (см. allDayDate в lib/calendar.ts; верно при разнице поясов до 12 ч).

export type FreeBusy = "free" | "tentative" | "busy" | "oof" | "working_elsewhere" | "no_data";
export type CalendarItemType = "single" | "occurrence" | "exception" | "recurring_master";
export type ResponseType = "unknown" | "organizer" | "tentative" | "accept" | "decline" | "no_response";

export interface CalendarPerson {
  name: string | null;
  email: string | null;
}

/** Событие в сетке; повторяющиеся приходят уже развёрнутыми в экземпляры. */
export interface CalendarEvent {
  calendar_pk: number;
  subject: string | null;
  start_ms: number;
  end_ms: number;
  is_all_day: boolean;
  location: string | null;
  organizer: CalendarPerson | null;
  free_busy: FreeBusy;
  calendar_type: CalendarItemType;
  is_meeting: boolean;
  is_cancelled: boolean;
  my_response: ResponseType;
  sensitivity: string | null;
  has_attachments: boolean;
  /** Подробности (тело, участники) уже в кэше. */
  has_details: boolean;
  /** Напоминание за N минут до начала; null — без напоминания. Может отсутствовать в старом ответе. */
  reminder_minutes?: number | null;
}

/** Ответ `calendar_events`: при ошибке сети — кэш (если есть) и текст ошибки по-русски. */
export interface CalendarRange {
  events: CalendarEvent[];
  from_cache: boolean;
  /** Когда окно последний раз забирали с сервера; null — кэш окно целиком не покрывает. */
  fetched_ms: number | null;
  error: string | null;
}

export interface Attendee {
  name: string | null;
  email: string | null;
  response: ResponseType;
  required: boolean;
}

export interface CalendarEventDetails {
  event: CalendarEvent;
  /** Тело уже очищено на бэкенде (без cid). */
  body_html: string | null;
  attendees: Attendee[];
  reminder_minutes: number | null;
  recurrence_text: string | null;
  from_cache: boolean;
  /** Обновить с сервера не удалось, показаны подробности из кэша. */
  error: string | null;
}

// --- календарь: запись, ответы на приглашения, напоминания ------------------------------------

/** Занятость, которую можно задать событию (без `no_data`). */
export type FreeBusyChoice = Exclude<FreeBusy, "no_data">;

/** Участник в запросе на создание или правку события. */
export interface EventParticipant {
  name: string | null;
  email: string;
}

/**
 * Запрос `calendar_create` и `calendar_update`: для правки окно шлёт все поля, бэкенд сам
 * сравнивает с кэшем и пишет на сервер только изменившиеся. Моменты — миллисекунды UTC;
 * у «весь день» — местные полуночи первого дня и дня после последнего.
 */
export interface EventRequest {
  /**
   * Окно видело участников и описание (редактор открыт с подробностями): пустые `required`,
   * `optional` и `body_html` значат «убрать». Без него бэкенд их не трогает.
   */
  details_known: boolean;
  subject: string;
  start_ms: number;
  end_ms: number;
  is_all_day: boolean;
  location: string | null;
  body_html: string | null;
  required: EventParticipant[];
  optional: EventParticipant[];
  /** За сколько минут напоминать; null — без напоминания. */
  reminder_minutes: number | null;
  free_busy: FreeBusyChoice;
  is_private: boolean;
}

export type MeetingResponse = "accept" | "tentative" | "decline";

/** Вид письма о встрече: приглашение, отмена, ответ участника, прочее. */
export type MeetingMessageKind = "request" | "cancellation" | "response" | "other";

/** Ответ `meeting_info`: письмо-приглашение (отмена, ответ) с полями встречи, GetItem по письму. */
export interface MeetingInfo {
  kind: MeetingMessageKind;
  start_ms: number | null;
  end_ms: number | null;
  is_all_day: boolean;
  location: string | null;
  organizer: CalendarPerson | null;
  /** Мой ответ на приглашение (у письма с сервера). */
  my_response: ResponseType;
  /** Приглашение устарело: организатор прислал более новое. */
  is_out_of_date: boolean;
  /** Встреча уже есть в календаре. */
  has_calendar_item: boolean;
  recurrence_text: string | null;
  /** Для ответа участника: что он ответил. */
  sender_response: ResponseType | null;
  /** Связанное событие в кэше календаря, если бэкенд его нашёл: для «Удалить из календаря». */
  calendar_pk?: number | null;
}

/** Напоминание о событии: приходит событием `reminder` и ответом `reminders_pending`. */
export interface ReminderDto {
  calendar_pk: number;
  subject: string | null;
  start_ms: number;
  end_ms: number;
  is_all_day: boolean;
  location: string | null;
  /** Минут до начала на момент отправки; отрицательное — уже началось. */
  minutes_left: number;
}

/** Событие `reminder`: напоминания, которые пора показать. */
export interface ReminderEvent {
  items: ReminderDto[];
}

// --- канал мгновенных уведомлений OWA ------------------------------------------------------
// Бэкенд держит открытым поток PendingNotificationRequest и по событиям сервера сам запускает
// синхронизацию папок. Окно только показывает состояние канала и реагирует на события.

/** Состояние канала; то же приходит событием `notify-status` при каждом изменении и ответом `notify_status`. */
export interface NotifyStatus {
  /** Поток открыт: изменения приходят от сервера сразу, таймер синхронизации — лишь страховка. */
  connected: boolean;
  /** С какого времени канал держится; null — не подключён. */
  since_ms: number | null;
  last_event_ms: number | null;
  /** Подписок, принятых сервером в текущем цикле. */
  subscriptions: number;
  /** Последняя ошибка канала (по-русски); при ней бэкенд переподключается с растущей паузой. */
  error: string | null;
  /** Тосты Windows о новых письмах (ключ desktop.notify_toasts; по умолчанию включены). */
  toasts_enabled: boolean;
}

/** Отправитель в событии `new-mail`: строка либо участник с именем и адресом. */
export type NewMailFrom = string | { name: string | null; email: string | null } | null;

/**
 * Событие `new-mail`: сервер сообщил о новом письме. Приходит до синхронизации папки, поэтому
 * письма в базе ещё может не быть; item_pk заполнен, только если бэкенд его уже нашёл.
 */
export interface NewMail {
  from: NewMailFrom;
  subject: string | null;
  preview: string | null;
  /** Серверный id письма (строкой или объектом ItemId); null, если сервер его не прислал. */
  item_id: string | { id: string; change_key?: string | null } | null;
  item_pk?: number | null;
  folder_pk: number | null;
}

// --- режим приложения, мастер первого запуска, настройки --------------------------------------
// Без учётной записи бэкенд стартует в режиме "setup": состояние почты не создаётся, окно показывает
// только мастер. Мастер проверяет вход, сохраняет пароль и config.json и перезапускает приложение.

/** Ответ `app_mode`: в каком режиме поднялось приложение и откуда взялась учётная запись. */
export interface AppMode {
  mode: "setup" | "mail";
  /** Хост и логин текущей учётной записи (в режиме setup — null). */
  host: string | null;
  user: string | null;
  /** Путь к config.json (показывается в мастере). */
  config_path: string;
  /** Учётная запись взята из переменных AIOWA_HOST/AIOWA_USER (режим разработки). */
  dev_env: boolean;
  /**
   * Запускать синхронизацию при старте окна: false только на первом старте после мастера со снятой
   * галочкой «Начать синхронизацию сразу». Нет поля (старый бэкенд) — запускать.
   */
  autostart_sync?: boolean;
  /**
   * Режим "setup" не из-за отсутствия учётной записи, а потому что база не открылась (например,
   * негодный db_path в config.json): текст ошибки для мастера. Нет поля или null — обычный первый запуск.
   */
  boot_error?: string | null;
}

/** Итог пробного входа (`setup_test_login`): ошибка уже по-русски. */
export interface LoginTest {
  ok: boolean;
  server_version: string | null;
  /** Почтовых папок в ящике, если запрос иерархии прошёл. */
  folders: number | null;
  error: string | null;
  /** Адрес сервера после нормализации (host[:port]), с которым шла проверка. */
  host?: string | null;
  /** Ящик, в который выполнен вход (сервер сообщил адрес и имя). */
  mailbox?: { email: string | null; display_name: string | null } | null;
  /** Базы этого ящика на диске, сначала полнее: мастер предлагает продолжить с первой. */
  stores?: FoundStore[];
  /** Где будет новая база, если начать с нуля (каталог из адреса ящика). */
  new_db_path?: string | null;
}

/** База ящика, найденная мастером после проверки входа. */
export interface FoundStore {
  path: string;
  /** Почему подходит: guid — тот же ящик точно, email — совпал адрес ящика, login — логин без домена. */
  kind: "guid" | "email" | "login";
  items: number;
  last_sync_ms: number | null;
  /** База с журналами и кэшем вложений, байт. */
  total_bytes: number;
}

export type Theme = "system" | "light" | "dark";
/** Письма в тёмной теме: в тёмных тонах или на светлом листе. */
export type DarkMail = "dark" | "light";

/** Ответ `settings_get`; изменяемые поля меняются через `settings_set` по одному или пачкой. */
export type ExternalImagesMode = "ask" | "never";

/** Папка ящика в «Хранилище»: с сервера и по базе (`folder_pk` — если приложение её знает). */
export interface StorageFolder {
  folder_pk: number | null;
  server_id: string;
  parent_id: string | null;
  name: string;
  folder_class: string | null;
  distinguished: string | null;
  total_count: number | null;
  size_bytes: number | null;
  local_items: number;
  local_cached_bytes: number;
}

export interface StorageInfo {
  quota_used: number | null;
  /** 0 — предупреждения нет. */
  quota_warning: number | null;
  /** 0 — запрета отправки нет. */
  quota_send: number | null;
  folders: StorageFolder[];
  db_size_bytes: number;
  cache_size_bytes: number;
}

/** Внешние картинки письма: `data:` по исходному адресу, сколько их в письме и сколько не загрузилось. */
export interface ExternalImages {
  images: Record<string, string>;
  total: number;
  failed: number;
}

export interface Settings {
  host: string;
  user: string;
  /** Глубина загрузки тел писем при синхронизации, дней; 0 — все. */
  body_days: number;
  /** Задержка автопометки прочитанным, мс; 0 — выключена. */
  auto_read_ms: number;
  /** Тосты Windows о новых письмах (тот же ключ, что у переключателя в строке состояния). */
  toasts: boolean;
  theme: Theme;
  /** Письма в тёмной теме; нет у старого бэкенда — в тёмных тонах. */
  dark_mail?: DarkMail;
  /** Интервал страховочной синхронизации, минут (при живом канале — не чаще раза в 10 минут). */
  sync_interval_min: number;
  /** Квота кэша вложений на диске, МБ. */
  attachment_cache_mb: number;
  /** Вложения больше этого размера синхронизация не скачивает (только по клику), МБ. */
  max_attachment_mb: number;
  /** Внешние картинки в письмах: `ask` — по кнопке (от доверенных — сразу), `never` — не загружать. */
  external_images?: ExternalImagesMode;
  /** Доверенные отправители внешних картинок (адреса в нижнем регистре). */
  trusted_image_senders?: string[];
  db_path: string;
  db_size_bytes: number;
  cache_size_bytes: number;
  /** Пароль лежит в диспетчере учётных данных Windows. */
  password_saved: boolean;
  /** Учётная запись из переменных AIOWA_HOST/AIOWA_USER: «забыть» её из окна нельзя. */
  dev_env?: boolean;
  config_path?: string;
}

/** Изменяемые поля настроек; `settings_set` принимает любое их подмножество. */
export type SettingsPatch = Partial<Pick<Settings, "body_days" | "auto_read_ms" | "toasts" | "theme" | "sync_interval_min" | "attachment_cache_mb" | "max_attachment_mb" | "dark_mail" | "external_images">>;

/** Допустимые диапазоны числовых настроек (те же проверяет бэкенд в `settings_set`). */
export const SETTINGS_LIMITS = {
  body_days: { min: 0, max: 3650 },
  auto_read_ms: { min: 0, max: 10_000 },
  sync_interval_min: { min: 1, max: 120 },
  attachment_cache_mb: { min: 100, max: 102_400 },
  max_attachment_mb: { min: 1, max: 200 },
} as const;

export const api = {
  accountInfo: () => invoke<AccountInfo>("account_info"),
  folders: () => invoke<Folder[]>("folders"),
  conversations: (folderPk: number, after?: { ms: number; pk: number }, limit = 100) =>
    invoke<Conversation[]>("conversations", { folderPk, afterMs: after?.ms ?? null, afterPk: after?.pk ?? null, limit }),
  conversation: (conversationPk: number) => invoke<Message[]>("conversation", { conversationPk }),
  /** Дешёвый ключ беседы: один запрос без тел и картинок. */
  conversationKey: (conversationPk: number) => invoke<MessageKey[]>("conversation_key", { conversationPk }),
  /** Поиск по локальной базе: письма и то, как понят запрос. Модель не участвует. */
  /** Поиск; `folder` — номер папки-рамки (п. 56): ищется в ней и во вложенных, без него — весь ящик. */
  search: (query: string, limit = 50, folder: number | null = null) => invoke<SearchResult>("search", { query, limit, folder }),
  searchAiStatus: () => invoke<SearchAiStatus>("search_ai_status"),
  /** Доводка запроса быстрой моделью; `null` — модель ничего не добавила к разбору без неё. */
  searchRefine: (query: string, limit = 50, folder: number | null = null) => invoke<SearchRefined | null>("search_refine", { query, limit, folder }),
  searchRefineCancel: () => invoke<void>("search_refine_cancel"),
  searchDigestPreview: (req: DigestRequest) => invoke<DigestPreview>("search_digest_preview", { req }),
  /** «Кратко по найденному»: события (догрузка, контекст, куски ответа, итог) — в `onEvent`. */
  searchDigest: (req: DigestRequest, onEvent: (e: DigestEvent) => void) => {
    const channel = new Channel<DigestEvent>();
    channel.onmessage = onEvent;
    return invoke<void>("search_digest", { req, onEvent: channel });
  },
  searchDigestCancel: (requestId: string) => invoke<void>("search_digest_cancel", { requestId }),
  /** Догрузить тело письма и инлайновые картинки с сервера (если их ещё нет) и вернуть свежий DTO. */
  messageFetch: (itemPk: number) => invoke<Message>("message_fetch", { itemPk }),
  /** Скачать вложение при необходимости и открыть системным приложением. */
  /** Открыть системным приложением; true — это вложенное письмо, окно показывает его само (п. 30). */
  attachmentOpen: (attachmentPk: number) => invoke<boolean>("attachment_open", { attachmentPk }),
  /** Открыть (или поднять открытое) окно просмотра вложений письма на этом вложении (п. 31). */
  attachmentWindow: (itemPk: number, attachmentPk: number) => invoke<void>("attachment_window", { itemPk, attachmentPk }),
  /** Вложения письма для окна просмотра (вместе с картинками текста — их окно отбрасывает само). */
  itemAttachments: (itemPk: number) => invoke<Attachment[]>("item_attachments", { itemPk }),
  /** Открыть беседу отдельным окном (п. 32) или поднять уже открытое; title — заголовок окна до загрузки. */
  messageWindow: (conversationPk: number, title: string | null, trash = false) => invoke<void>("message_window", { conversationPk, title, trash }),
  /**
   * Письмо в работе отдельным окном (п. 32): localId — локальный черновик, который окно поднимет
   * (перенос из композера), draftItemPk — черновик из «Черновиков». Окно с тем же письмом поднимается.
   */
  composeWindow: (localId: string | null, draftItemPk: number | null) => invoke<void>("compose_window", { localId, draftItemPk }),
  /** Вложенное письмо .eml, разобранное для показа (шапка, текст, вложения). */
  attachmentMessage: (attachmentPk: number) => invoke<EmbeddedMessage>("attachment_message", { attachmentPk }),
  /** Вложение вложенного письма: открыть (save = false) или «Сохранить как…» (путь, null — отмена). */
  attachmentMessagePart: (attachmentPk: number, index: number, save: boolean) => invoke<string | null>("attachment_message_part", { attachmentPk, index, save }),
  /**
   * Вложение вложенного письма — своим окном просмотра, как вложение письма ящика (п. 55): картинка,
   * PDF, текст или письмо внутри письма. false — окно не открыто (письмо вложено слишком глубоко).
   */
  attachmentPartWindow: (attachmentPk: number, index: number) => invoke<boolean>("attachment_part_window", { attachmentPk, index }),
  /** Файлы вложенного письма для его окна просмотра (как itemAttachments у письма ящика). */
  partAttachments: (parentPk: number) => invoke<Attachment[]>("part_attachments", { parentPk }),
  /** Скачать при необходимости и показать диалог «Сохранить как»; null — пользователь отменил. */
  attachmentSaveAs: (attachmentPk: number) => invoke<string | null>("attachment_save_as", { attachmentPk }),
  /** Показать в Проводнике файл, только что сохранённый «Сохранить как…» (п. 44 обкатки): папка с выделенным файлом. */
  revealSaved: (path: string) => invoke<void>("reveal_saved", { path }),
  /** Скачать при необходимости и вернуть адрес файла в кэше по протоколу aiowa-att для предпросмотра. */
  attachmentPreviewUrl: (attachmentPk: number) => invoke<PreviewDto>("attachment_preview_url", { attachmentPk }),
  /** Открыть ссылку (http, https, mailto) во внешнем приложении. */
  openExternal: (url: string) => invoke<void>("open_external", { url }),
  /**
   * Запуск инкрементальной синхронизации; если она уже идёт, просто возвращает текущий статус.
   * `folders` — только эти папки (folder_pk), иначе все почтовые.
   */
  syncStart: (days?: number, folders?: number[]) => invoke<SyncStatus>("sync_start", { days: days ?? null, folders: folders ?? null }),
  syncStatus: () => invoke<SyncStatus>("sync_status"),
  syncCancel: () => invoke<SyncStatus>("sync_cancel"),

  // --- запись: сначала локально, затем на сервер; отказ по письму приходит в failed -------------
  itemsMarkRead: (itemPks: number[], read: boolean) => invoke<WriteReport>("items_mark_read", { itemPks, read }),
  itemsSetFlag: (itemPks: number[], flagged: boolean) => invoke<WriteReport>("items_set_flag", { itemPks, flagged }),
  itemsMove: (itemPks: number[], folderPk: number) => invoke<WriteReport>("items_move", { itemPks, folderPk }),
  /** permanent=false — в «Удалённые» (из самих «Удалённых» откажет), permanent=true — навсегда. */
  itemsDelete: (itemPks: number[], permanent: boolean) => invoke<WriteReport>("items_delete", { itemPks, permanent }),
  /** Письма беседы; с folderPk — только лежащие в этой папке. */
  conversationItemPks: (conversationPk: number, folderPk: number | null) => invoke<number[]>("conversation_item_pks", { conversationPk, folderPk }),

  // --- запись с окном отмены: локально сразу, на сервер через 6 с (или по items_commit) --------
  /** `folderPk` — папка назначения для move и archive; `permanent` — только для delete. */
  itemsStage: (action: StageAction, itemPks: number[], folderPk: number | null, permanent = false) => invoke<StagedDto>("items_stage", { action, itemPks, folderPk, permanent }),
  /** Откатить, пока окно отмены не истекло; иначе отказ «Отмена уже невозможна». */
  itemsUndo: (stageId: string) => invoke<WriteReport>("items_undo", { stageId }),
  /** Отправить на сервер сейчас, не дожидаясь таймера. */
  itemsCommit: (stageId: string) => invoke<WriteReport | void>("items_commit", { stageId }),

  // --- папки -------------------------------------------------------------------------------
  /** Создать папку; parentPk null — в корне ящика. После — событие folders-changed. */
  folderCreate: (parentPk: number | null, name: string) => invoke<Folder>("folder_create", { parentPk, name }),
  folderRename: (folderPk: number, name: string) => invoke<Folder>("folder_rename", { folderPk, name }),
  /** permanent=false — в «Удалённые» вместе с подпапками и письмами, permanent=true — навсегда. */
  folderDelete: (folderPk: number, permanent: boolean) => invoke<void>("folder_delete", { folderPk, permanent }),
  /** Перенести свою папку в другую почтовую папку или в корень ящика (`targetPk` null). */
  folderMove: (folderPk: number, targetPk: number | null) => invoke<Folder>("folder_move", { folderPk, targetPk }),
  /** Очистить папку: письма — в «Удалённые» или навсегда (из «Удалённых» и «Нежелательной»); `subfolders` — с подпапками. */
  folderEmpty: (folderPk: number, subfolders: boolean) => invoke<{ items: number; permanent: boolean }>("folder_empty", { folderPk, subfolders }),
  /** «Хранилище»: квота ящика, размеры всех папок на сервере и место на компьютере. */
  storageInfo: () => invoke<StorageInfo>("storage_info"),
  /** Свёрнутые ветки дерева папок из базы учётной записи (удалённые на сервере папки выброшены). */
  foldersCollapsedGet: () => invoke<number[]>("folders_collapsed_get"),
  /** Сохранить свёрнутые ветки целиком; в базе — серверные идентификаторы папок. */
  foldersCollapsedSet: (folderPks: number[]) => invoke<void>("folders_collapsed_set", { folderPks }),

  // --- композер ----------------------------------------------------------------------------
  /** Заготовка композера: для ответа/пересылки itemPk — исходное письмо. */
  composeContext: (kind: ComposeKind, itemPk: number | null) => invoke<ComposeContext>("compose_context", { kind, itemPk }),
  /** Черновик → вложения → отправка; отказ после создания черновика приходит в SendReport (draft_saved). */
  composeSend: (req: ComposeRequest, onUpload?: (p: UploadProgress) => void) => invoke<SendReport>("compose_send", { req, onProgress: uploadChannel(onUpload) }),
  /** Сохранить черновик вместе с файлами (create или update по draft_server_id → новые файлы → удаление убранных), без отправки. */
  composeSaveDraft: (req: ComposeRequest, onUpload?: (p: UploadProgress) => void) => invoke<SendReport>("compose_save_draft", { req, onProgress: uploadChannel(onUpload) }),
  /** Заготовка композера из черновика в базе (текст с сервера, если локального тела нет). */
  composeOpenDraft: (itemPk: number) => invoke<ComposeContext>("compose_open_draft", { itemPk }),
  /** Автосохранение: без draftServerId — create_draft, с ним — update_draft; вложения не трогает. */
  composeAutosave: (req: ComposeRequest, draftServerId: string | null) => invoke<DraftRef>("compose_autosave", { req, draftServerId }),
  /** «Развернуть» цитату ответа или пересылки: письмо сохраняется черновиком, его тело с цитатой — в редактор. */
  composeExpandQuote: (req: ComposeRequest) => invoke<ExpandedQuote>("compose_expand_quote", { req }),
  /** Удалить черновик: на сервере — в «Удалённые», локально — сразу из «Черновиков». */
  composeDiscardDraft: (draftServerId: string) => invoke<void>("compose_discard_draft", { draftServerId }),
  /** Локальный черновик композера в базе (переживает падение и закрытие окна). */
  composeLocalSave: (draft: LocalDraft) => invoke<void>("compose_local_save", { draft }),
  composeLocalDrop: (draftId: string) => invoke<void>("compose_local_drop", { draftId }),
  /** Локальные черновики, оставшиеся с прошлого запуска, свежие первыми (кроме открытых в окнах черновиков). */
  composeLocalList: () => invoke<LocalDraft[]>("compose_local_list"),
  /** Один локальный черновик; null — его уже нет. */
  composeLocalGet: (draftId: string) => invoke<LocalDraft | null>("compose_local_get", { draftId }),
  /**
   * Письмо агента открывается в редакторе: `draft` — каким его увидит автор (с подписью, отметка
   * `mcp:…`), `seenMs` — `updated_ms` прочитанного. null — записано, письмо теперь авторское и агент
   * его больше не правит; иначе агент успел его поправить — вернулось то, что лежит в базе.
   */
  composeLocalClaim: (draft: LocalDraft, seenMs: number) => invoke<LocalDraft | null>("compose_local_claim", { draft, seenMs }),
  /** Файловые вложения черновика на сервере (окно черновика показывает уже приложенные файлы). */
  composeDraftAttachments: (draftServerId: string) => invoke<DraftAttachment[]>("compose_draft_attachments", { draftServerId }),
  /** Подсказки адресатов по началу адреса или слову имени. */
  recipientsSuggest: (prefix: string, limit?: number) => invoke<RecipientSuggestion[]>("recipients_suggest", { prefix, limit: limit ?? null }),
  /**
   * Поиск по справочнику организации: сервер с таймаутом 10 с (повтор запроса за 10 минут — его же
   * ответ из базы); `cacheOnly` — сразу и без сервера, кэш справочника на время, пока ищет сервер.
   * Запрос короче 2 символов — пусто.
   */
  directorySearch: (query: string, limit?: number, cacheOnly = false) => invoke<DirectorySearch>("directory_search", { query, limit: limit ?? null, cacheOnly }),
  /** Карточка контакта: справочник (кэш или сервер; `refresh` — заново с сервера) и счётчики переписки. */
  contactCard: (email: string, refresh = false) => invoke<ContactCard>("contact_card", { email, refresh }),
  /** Фото из кэша справочника по адресам, без сети: адрес в нижнем регистре → data:-адрес. */
  contactPhotos: (emails: string[]) => invoke<Record<string, string>>("contact_photos", { emails }),
  /** Фото одного человека: кэш не старше недели или ResolveNames; null — фото нет; сервер не ответил — ошибка. */
  contactPhoto: (email: string) => invoke<string | null>("contact_photo", { email }),
  /** Участники списка рассылки (ExpandDL на сервере). */
  directoryExpand: (email: string) => invoke<DirectoryPerson[]>("directory_expand", { email }),
  /** «Организация»: списки, выбранный список, счётчики и занятие фоновой очереди (без сети). */
  orgStatus: () => invoke<OrgStatus>("org_status"),
  /** «Организация»: люди выбранного списка по имени; `query` — слова поиска, `withPhoto` — только с фото. */
  orgPeople: (query = "", withPhoto = false) => invoke<OrgPeople>("org_people", { query, withPhoto }),
  /** «Организация»: уменьшенные фото по адресам (до 300 за вызов): адрес в нижнем регистре → data:-адрес. */
  orgThumbs: (emails: string[]) => invoke<Record<string, string>>("org_thumbs", { emails }),
  /** «Организация»: фото человека в полном размере; null — фото нет или оно ещё не загружено. */
  orgPhoto: (email: string) => invoke<string | null>("org_photo", { email }),
  /** «Организация»: включить или выключить фоновую загрузку. */
  orgSetEnabled: (enabled: boolean) => invoke<void>("org_set_enabled", { enabled }),
  /** «Организация»: выбрать адресный список. */
  orgSetList: (listId: string) => invoke<void>("org_set_list", { listId }),
  /** «Организация»: открыть в Проводнике папку с фото и catalog.json. */
  orgOpenFolder: () => invoke<void>("org_open_folder"),
  /** Личные контакты из базы по словам запроса (пустой — все), группы после контактов. */
  contactsList: (query = "", limit?: number) => invoke<PersonalContact[]>("contacts_list", { query, limit: limit ?? null }),
  /** Личный контакт с таким адресом (для карточки); null — в своих контактах его нет. */
  contactPersonal: (email: string) => invoke<PersonalContact | null>("contact_personal", { email }),
  /** Сколько контактов в базе и какие папки контактов есть. */
  contactsStatus: () => invoke<ContactsStatus>("contacts_status"),
  /** Создать (`contactPk` null) или изменить личный контакт на сервере; возвращает его из базы. */
  contactSave: (contactPk: number | null, form: ContactForm) => invoke<PersonalContact>("contact_save", { contactPk, form }),
  /** Удалить личный контакт (на сервере он уходит в «Удалённые»). */
  contactDelete: (contactPk: number) => invoke<void>("contact_delete", { contactPk }),
  /** Что умеет справочник на этом сервере: раскрытие списков рассылки бывает не реализовано (§ 5l). */
  directoryCapabilities: () => invoke<{ can_expand: boolean }>("directory_capabilities"),
  signatureGet: () => invoke<SignatureDto>("signature_get"),
  signatureSet: (html: string, autoAdd: boolean) => invoke<void>("signature_set", { html, autoAdd }),
  /** Подпись из настроек OWA; сохраняется локально; отказ строкой, если подписи нет. */
  signatureImportOwa: () => invoke<SignatureDto>("signature_import_owa"),
  /** Системный диалог выбора файлов; отмена — пустой список. */
  attachmentsPick: () => invoke<PickedFile[]>("attachments_pick"),
  /**
   * Файл, брошенный в письмо (п. 37 обкатки): пути к нему у страницы нет, поэтому содержимое уходит
   * телом вызова, а имя — заголовком (UTF-8 в base64: в заголовке допустим только ASCII). Бэкенд
   * кладёт копию в данные приложения и возвращает её как выбранный файл.
   */
  /**
   * Вложение письма, перетащенное в письмо, которое пишется (п. 43 обкатки): бэкенд берёт файл из кэша
   * (или скачивает) и отдаёт копию как выбранный файл.
   */
  attachmentToCompose: (attachmentPk: number) => invoke<PickedFile>("attachment_to_compose", { attachmentPk }),
  /** Открыть системным приложением файл, приложенный к письму и ещё не загруженный на сервер (п. 57 обкатки). */
  composeFileOpen: (path: string) => invoke<void>("compose_file_open", { path }),
  /**
   * Вложение черновика, записи которого у окна нет (п. 57): запись в базе, если черновик уже
   * синхронизирован, — дальше окно открывает его как вложение письма; иначе бэкенд сам скачал файл и
   * отдал его системному приложению (null).
   */
  composeAttachmentOpen: (draftServerId: string, attachmentServerId: string) => invoke<StoredAttachment | null>("compose_attachment_open", { draftServerId, attachmentServerId }),
  /** Содержимое копии, сохранённой attachmentDrop: по нему окно показывает картинку текста после восстановления письма. */
  attachmentDroppedRead: (path: string) => invoke<ArrayBuffer>("attachment_dropped_read", { path }),
  attachmentDrop: async (file: File) => {
    const name = btoa(String.fromCharCode(...new TextEncoder().encode(file.name)));
    return invoke<PickedFile>("attachment_drop", new Uint8Array(await file.arrayBuffer()), { headers: { "x-file-name": name } });
  },

  // --- окно --------------------------------------------------------------------------------
  /** Пока в композере несохранённое письмо: крестик и Alt+F4 не закрывают окно, а шлют событие close-requested. */
  windowCloseGuard: (enabled: boolean) => invoke<void>("window_close_guard", { enabled }),
  /** Пользователь подтвердил закрытие окна. */
  windowCloseConfirmed: () => invoke<void>("window_close_confirmed"),
  /** Раскладки Snap у своей кнопки «Развернуть» (Win+Z); false — выключены в Windows или окно не в фокусе. */
  windowSnapLayouts: () => invoke<boolean>("window_snap_layouts"),

  // --- календарь ---------------------------------------------------------------------------
  /**
   * События окна [startMs, endMs) в UTC. Без `refresh` — только кэш, что есть (fetched_ms говорит,
   * когда окно забирали, null — не покрыто), о догрузке решает окно; с `refresh` — всегда сервер.
   */
  calendarEvents: (startMs: number, endMs: number, refresh: boolean) => invoke<CalendarRange>("calendar_events", { startMs, endMs, refresh }),
  /** Подробности события: тело, участники, напоминание, текст повторения; с `refresh` — перечитать с сервера. */
  calendarEventDetails: (calendarPk: number, refresh: boolean) => invoke<CalendarEventDetails>("calendar_event_details", { calendarPk, refresh }),

  // --- календарь: запись -------------------------------------------------------------------
  /** Создать событие; при участниках сервер сам рассылает приглашения. Возвращает событие из обновлённого кэша. */
  calendarCreate: (req: EventRequest) => invoke<CalendarEvent>("calendar_create", { req }),
  /** Изменить событие (у повторяющегося — именно этот экземпляр); `sendUpdates` — разослать обновление участникам. */
  calendarUpdate: (calendarPk: number, req: EventRequest, sendUpdates: boolean) => invoke<CalendarEvent>("calendar_update", { calendarPk, req, sendUpdates }),
  /** Удалить событие (в «Удалённые»); `sendCancellations` — разослать участникам отмену. */
  calendarDelete: (calendarPk: number, sendCancellations: boolean) => invoke<void>("calendar_delete", { calendarPk, sendCancellations }),
  /** Ответить на приглашение по событию календаря; `sendResponse` — отправить ответ организатору. */
  calendarRespond: (calendarPk: number, response: MeetingResponse, sendResponse: boolean) => invoke<void>("calendar_respond", { calendarPk, response, sendResponse }),
  /** Поля встречи из письма-приглашения (отмены, ответа): GetItem по письму, кэш в памяти бэкенда. */
  meetingInfo: (itemPk: number) => invoke<MeetingInfo>("meeting_info", { itemPk }),
  /** Ответить на приглашение по письму; после — события items-changed и calendar-changed. */
  meetingRespond: (itemPk: number, response: MeetingResponse, sendResponse: boolean) => invoke<void>("meeting_respond", { itemPk, response, sendResponse }),

  // --- напоминания -------------------------------------------------------------------------
  /** Напоминания, которые пора показать (на старте окна). */
  remindersPending: () => invoke<ReminderDto[]>("reminders_pending"),
  reminderDismiss: (calendarPk: number) => invoke<void>("reminder_dismiss", { calendarPk }),
  reminderSnooze: (calendarPk: number, minutes: number) => invoke<void>("reminder_snooze", { calendarPk, minutes }),

  // --- канал уведомлений -------------------------------------------------------------------
  notifyStatus: () => invoke<NotifyStatus>("notify_status"),
  /** Включить или выключить тосты Windows о новых письмах; новое состояние придёт событием `notify-status`. */
  notifySetToasts: (enabled: boolean) => invoke<void>("notify_set_toasts", { enabled }),
  /** Ключ письма из события `new-mail` по серверному id; null — синхронизация его ещё не дотянула. */
  mailItemPk: (serverId: string) => invoke<number | null>("mail_item_pk", { serverId }),

  // --- режим, мастер первого запуска (работают в обоих режимах) ----------------------------
  /** Старый бэкенд без этой команды — считать режимом "mail". */
  appMode: () => invoke<AppMode>("app_mode"),
  /** Пробный вход с этим паролем: ничего не сохраняет. */
  setupTestLogin: (host: string, user: string, password: string) => invoke<LoginTest>("setup_test_login", { host, user, password }),
  /**
   * Сохранить пароль и config.json и перезапустить приложение: ответ может не успеть прийти.
   * `dbPath` — найденная база ящика («Продолжить с этой базой»); null — новая база.
   */
  setupSave: (host: string, user: string, password: string, bodyDays: number, startSync: boolean, dbPath: string | null = null) => invoke<void>("setup_save", { host, user, password, bodyDays, startSync, dbPath }),

  // --- настройки (режим mail) ----------------------------------------------------------------
  settingsGet: () => invoke<Settings>("settings_get"),
  /** Частичное обновление; бэкенд может вернуть свежие настройки целиком или ничего. */
  settingsSet: (patch: SettingsPatch) => invoke<Settings | null | void>("settings_set", { patch }),
  /** Отправитель в список доверенных для внешних картинок (`trusted`) или из него; новые настройки. */
  settingsTrustImageSender: (email: string, trusted: boolean) => invoke<Settings>("settings_trust_image_sender", { email, trusted }),
  /** Внешние картинки письма (по кнопке или от доверенного отправителя); отказ — настройка «не загружать». */
  externalImages: (itemPk: number) => invoke<ExternalImages>("external_images", { itemPk }),
  /** Проверить вход с новым паролем и при успехе сохранить его; при отказе пароль не меняется. */
  settingsChangePassword: (password: string) => invoke<void>("settings_change_password", { password }),
  /** Удалить пароль и учётную запись из конфига (база остаётся на диске) и перезапуститься в мастер. */
  settingsForgetAccount: () => invoke<void>("settings_forget_account"),
  /** Открыть каталог базы в Проводнике. */
  settingsOpenDataDir: () => invoke<void>("settings_open_data_dir"),

  // --- ИИ: подключения к моделям (docs/ai-layer-design.md § 3) --------------------------------
  aiSettings: () => invoke<AiSettings>("ai_settings"),
  aiSettingsSet: (patch: AiSettingsPatch) => invoke<AiSettings>("ai_settings_set", { patch }),
  /** Сохранить подключение; `key` — новый ключ (пустой — не менять), `clearKey` — убрать сохранённый. Ключ обратно не возвращается. */
  aiProfileSave: (profile: AiProfileInput, key: string | null, clearKey: boolean) => invoke<AiSettings>("ai_profile_save", { profile, key, clearKey }),
  aiProfileDelete: (id: string) => invoke<AiSettings>("ai_profile_delete", { id }),
  /** «Проверить»: список моделей и короткий ответ выбранной модели. */
  aiProfileTest: (id: string) => invoke<AiTest>("ai_profile_test", { id }),
  aiJournal: () => invoke<AiJournal>("ai_journal"),
  /** Доступ внешних агентов к почте через MCP-сервер AIOWA: настройки и журнал обращений. */
  mcpSettings: () => invoke<McpSettings>("mcp_settings"),
  mcpSettingsSet: (patch: McpSettingsPatch) => invoke<McpSettings>("mcp_settings_set", { patch }),
  /** Папка выгрузки вложений для агента: системный диалог (отмена — null), запись пути (null — убрать). */
  mcpExportDirPick: () => invoke<McpSettings | null>("mcp_export_dir_pick"),
  mcpExportDirSet: (path: string | null) => invoke<McpSettings>("mcp_export_dir_set", { path }),
  /** Показать выгруженный агенту файл в Проводнике (только файл из журнала выгрузок). */
  mcpExportReveal: (path: string) => invoke<void>("mcp_export_reveal", { path }),
  /** Доступен ли «Совет» (ИИ включён, модель назначена) и какая модель его даёт. */
  aiAdviceStatus: () => invoke<AiAdviceStatus>("ai_advice_status"),
  /** «Что уйдёт в модель»: собранный промпт без отправки. */
  aiAdvicePreview: (req: AdviceRequest) => invoke<AdvicePreview>("ai_advice_preview", { req }),
  /** «Посоветовать»: события (контекст, куски ответа, итог) — в `onEvent`; промис — конец или отказ. */
  aiAdvice: (req: AdviceRequest, onEvent: (e: AdviceEvent) => void) => {
    const channel = new Channel<AdviceEvent>();
    channel.onmessage = onEvent;
    return invoke<void>("ai_advice", { req, onEvent: channel });
  },
  aiAdviceCancel: (requestId: string) => invoke<void>("ai_advice_cancel", { requestId }),

  // --- агент (docs/agent-design.md § 12) -----------------------------------------------------
  /** Открыть окно «Агент» или поднять уже открытое; `conversation` — разговор, который оно покажет сразу. */
  agentWindow: (conversation: number | null = null) => invoke<void>("agent_window", { conversation }),
  /** Открыть окно «Справка» (или поднять уже открытое). */
  helpWindow: () => invoke<void>("help_window"),
  /** Напоминания агента: ждущие срока первыми. */
  agentSchedules: () => invoke<AgentSchedule[]>("agent_schedules"),
  /** Поставить напоминание (без номера) или поправить его. */
  agentScheduleSave: (form: AgentScheduleForm) => invoke<AgentSchedule>("agent_schedule_save", { form }),
  agentScheduleCancel: (id: number) => invoke<void>("agent_schedule_cancel", { id }),
  agentScheduleRestore: (id: number) => invoke<void>("agent_schedule_restore", { id }),
  /** Удалить напоминание вместе с историей запусков. */
  agentScheduleDelete: (id: number) => invoke<void>("agent_schedule_delete", { id }),
  /** Запустить напоминание сейчас; возвращает номер разговора, в котором идёт ход. */
  agentScheduleRun: (id: number) => invoke<number>("agent_schedule_run", { id }),
  agentSettings: () => invoke<AgentSettings>("agent_settings"),
  agentSettingsSet: (patch: AgentSettingsPatch) => invoke<AgentSettings>("agent_settings_set", { patch }),
  /** Готов ли агент к просьбе и какая модель будет работать. */
  agentStatus: () => invoke<AgentStatus>("agent_status"),
  agentConversations: () => invoke<AgentConversation[]>("agent_conversations"),
  /** Лента разговора из базы агента: её же окно перечитывает по событиям хода. */
  agentConversation: (id: number) => invoke<AgentConversationView>("agent_conversation", { id }),
  agentConversationRename: (id: number, title: string) => invoke<void>("agent_conversation_rename", { id, title }),
  agentConversationDelete: (id: number) => invoke<void>("agent_conversation_delete", { id }),
  /** Начать ход (без `conversation` — новый разговор). Возвращает номер разговора сразу; ход идёт в фоне. */
  agentAsk: (conversation: number | null, text: string) => invoke<number>("agent_ask", { conversation, text }),
  /** Продолжить прерванный ход. */
  agentContinue: (conversation: number) => invoke<number>("agent_continue", { conversation }),
  agentCancel: (conversation: number) => invoke<void>("agent_cancel", { conversation }),
  agentInstructions: () => invoke<string>("agent_instructions"),
  agentInstructionsSet: (text: string) => invoke<void>("agent_instructions_set", { text }),
  /** Пометки письма, подготовленного встроенным агентом; `null` — пометок нет или письмо не его. */
  agentDraftMarks: (draftId: string) => invoke<AgentDraftMarks | null>("agent_draft_marks", { draftId }),
  /** Ответ на вопрос окна письма при отправке помеченного письма — в журнал агента. */
  agentDraftDecision: (draftId: string, decision: AgentDraftDecision, values: string[]) => invoke<void>("agent_draft_decision", { draftId, decision, values }),
  /** Открыть письмо, беседу или вложение, на которое смотрел шаг агента. */
  agentOpenTarget: (kind: AgentTarget["kind"], id: number) => invoke<void>("agent_open_target", { kind, id }),
  // Память агента (§ 9): заметки с версиями в базе агента.
  agentMemoryList: () => invoke<AgentNoteBrief[]>("agent_memory_list"),
  /** Заметка целиком и её история, свежие версии первыми. */
  agentMemoryNote: (id: number) => invoke<AgentNoteView>("agent_memory_note", { id }),
  /** Сохранить заметку: без `id` — новая; `base_version` — версия, которую правили. */
  agentMemorySave: (form: AgentNoteForm) => invoke<AgentNote>("agent_memory_save", { form }),
  agentMemoryDelete: (id: number) => invoke<void>("agent_memory_delete", { id }),
  /** Вернуть прежнюю версию: её текст становится новой версией. */
  agentMemoryRestore: (id: number, version: number) => invoke<AgentNote>("agent_memory_restore", { id, version }),
  /** Отменить запись агента; работает, пока её версия — последняя. */
  agentMemoryUndo: (id: number, version: number) => invoke<void>("agent_memory_undo", { id, version }),
  /** Выгрузить заметки в папку файлами .md; без `dir` папку выбирает владелец, отмена — `null`. */
  agentMemoryExport: (dir: string | null = null) => invoke<{ dir: string; files: number } | null>("agent_memory_export", { dir }),
  /** Загрузить заметки из файлов .md папки; отмена выбора — `null`. */
  agentMemoryImport: (dir: string | null = null) => invoke<AgentMemoryImported | null>("agent_memory_import", { dir }),
};

// --- агент --------------------------------------------------------------------------------------

/** Глубина рассуждений модели. */
export type AgentEffort = "low" | "medium" | "high" | "xhigh" | "max";

export interface AgentSettings {
  enabled: boolean;
  /** Агенту разрешено готовить письма. */
  drafts: boolean;
  /** Подключение из вкладки «ИИ»; `null` — не назначено. */
  profile: string | null;
  effort: AgentEffort | null;
  /** Сколько исполнителей работает одновременно: от 0 (агент обходится без них) до 4. */
  executors: number;
  /** Подключение для исполнителей; `null` — та же модель, что у агента. */
  executor_profile: string | null;
  /** Агенту разрешено искать в сети. */
  web_search: boolean;
  /** Адрес поиска; `null` — поиск своего сервера модели. */
  web_search_url: string | null;
}

/** `null` у подключения и глубины — снять; отсутствие поля — не менять. */
export interface AgentSettingsPatch {
  enabled?: boolean;
  drafts?: boolean;
  profile?: string | null;
  effort?: AgentEffort | null;
  executors?: number;
  executor_profile?: string | null;
  web_search?: boolean;
  web_search_url?: string | null;
}

export interface AgentStatus {
  ready: boolean;
  /** Почему агент не готов и где это исправить. */
  problem: string | null;
  profile_name: string | null;
  model: string | null;
  place: AiPlace | null;
  drafts: boolean;
  effort: AgentEffort | null;
  /** Сколько исполнителей работает одновременно; 0 — без них. */
  executors: number;
  /** Модель исполнителей, если она не та же, что у агента. */
  executor_model: string | null;
  /** Агент ищет в сети: выключатель включён и адрес поиска известен. */
  web_search: boolean;
  /** Поиск включён, но работать не будет: почему. */
  web_search_problem: string | null;
}

export interface AgentConversation {
  id: number;
  title: string;
  state: "idle" | "running" | "interrupted";
  step: number;
  created_ms: number;
  updated_ms: number;
  /** Напоминание, которое начало этот разговор. */
  schedule: number | null;
}

/** Когда срабатывает напоминание: разово или по дням недели (биты с понедельника, минуты от полуночи). */
export type AgentScheduleWhen = { kind: "once"; at_ms: number } | { kind: "repeat"; time_min: number; days: number };

/** Запуск напоминания. */
export interface AgentScheduleRun {
  id: number;
  schedule_id: number;
  due_ms: number;
  started_ms: number;
  finished_ms: number | null;
  /** Сколько сроков пропущено до этого запуска. */
  missed: number;
  conversation: number | null;
  /** Чем кончился ход; `interrupted` — оборван вместе с программой; `null` — ещё идёт. */
  outcome: AgentTurnEnd | "failed" | "interrupted" | null;
}

export interface AgentSchedule {
  id: number;
  task: string;
  message_id: number | null;
  when: AgentScheduleWhen;
  /** Когда срабатывает, словами. */
  when_text: string;
  state: "active" | "done" | "cancelled";
  next_ms: number | null;
  /** Поставил агент по просьбе владельца или владелец в окне. */
  author: "agent" | "owner";
  /** Разговор, в котором напоминание поставлено. */
  conversation: number | null;
  created_ms: number;
  updated_ms: number;
  /** Срок настал, а запуска ещё не было: агент не готов или занят. */
  overdue: boolean;
  last_run: AgentScheduleRun | null;
  /** Письмо, к которому относится напоминание, если оно ещё есть в базе. */
  letter: AgentHint | null;
}

export interface AgentScheduleForm {
  id: number | null;
  task: string;
  when: AgentScheduleWhen;
}

/** Что шаг агента сделал с напоминаниями. */
export interface AgentScheduleChange {
  schedule_id: number;
  op: "create" | "cancel";
  task: string;
  when: string;
  next_ms: number | null;
}

/** Пометка письма агента: новый адрес, вложение из чужой беседы, файл с диска. */
export interface AgentMark {
  kind: "new_address" | "foreign_attachment" | "disk_file";
  /** Адрес или имя файла. */
  value: string;
  note: string;
  /** Откуда взято: какой шаг и какая строка его результата. */
  origin?: { result_id: number; tool: string; args: string; line: string } | null;
}

/** Что читалось до подготовки письма: вызов чтения с аргументами. */
export interface AgentSource {
  tool: string;
  args: Record<string, unknown> | null;
}

export interface AgentTarget {
  kind: "message" | "conversation" | "attachment";
  id: number;
}

/** Письмо, подготовленное или поправленное шагом. */
export interface AgentDraftNote {
  draft_id: string;
  tool: string;
  marks: AgentMark[];
  sources: AgentSource[];
  /** Ответ инструмента: вид письма, тема, адресаты, вложения. */
  letter: { kind?: string; subject?: string; to?: string[]; cc?: string[]; attachments?: { name: string; size?: number }[] } | null;
  /** Текст письма из вызова; у правки, не менявшей текст, его нет. */
  body: string | null;
}

/** Работа исполнителя, запущенного шагом агента. */
export interface AgentChildRun {
  conversation: number;
  /** `running` — работает; `done` — ход закончен (чем — в `end`); `interrupted` — оборван вместе с программой. */
  state: "running" | "done" | "interrupted";
  end: AgentTurnEnd | null;
  model: string | null;
  /** Обращений к модели: сделано или идёт по счёту. */
  model_calls: number;
  ms: number | null;
  steps: AgentStep[];
}

export interface AgentStep {
  call_id: string;
  tool: string;
  /** Подпись составил код AIOWA, а не модель. */
  label: string;
  state: "pending" | "ok" | "error" | "rejected" | "skipped";
  note: string | null;
  chars: number | null;
  images: number | null;
  ms: number | null;
  draft: AgentDraftNote | null;
  /** Запись в память, сделанная шагом. */
  memory: AgentMemoryChange | null;
  /** Напоминание, поставленное или отменённое шагом. */
  schedule: AgentScheduleChange | null;
  /** Работа исполнителя, если шаг его запустил. */
  child: AgentChildRun | null;
  target: AgentTarget | null;
}

/** `owner` — со слов владельца (агент следует заметке); `mail` — по письмам (для агента это данные). */
export type AgentNoteKind = "owner" | "mail";

/** Источник версии заметки: слова владельца, письмо, правка в окне или файл. */
export interface AgentNoteSource {
  kind?: "owner" | "mail" | "manual" | "import";
  quote?: string;
  message_id?: number | null;
  conversation?: number;
  restored?: number;
  undone?: number;
  file?: string;
}

export interface AgentMemoryChange {
  note_id: number;
  name: string;
  /** Версия, которая получилась. */
  version: number;
  /** Версия до записи; `null` — заметки не было. */
  previous: number | null;
  op: "write" | "append" | "replace";
  kind: AgentNoteKind;
  source: AgentNoteSource;
}

export interface AgentNoteBrief {
  id: number;
  name: string;
  description: string;
  kind: AgentNoteKind;
  version: number;
  updated_ms: number;
  chars: number;
}

export interface AgentNote {
  id: number;
  name: string;
  description: string;
  body: string;
  kind: AgentNoteKind;
  version: number;
  created_ms: number;
  updated_ms: number;
  deleted: boolean;
}

export interface AgentNoteVersion {
  version: number;
  at_ms: number;
  author: "agent" | "owner";
  op: "write" | "append" | "replace" | "edit" | "restore" | "undo" | "delete" | "import";
  name: string;
  description: string;
  body: string;
  kind: AgentNoteKind;
  deleted: boolean;
  source: AgentNoteSource;
  /** Письмо-источник, если оно ещё есть в базе. */
  letter: AgentHint | null;
}

export interface AgentNoteView {
  note: AgentNote;
  versions: AgentNoteVersion[];
}

export interface AgentNoteForm {
  id: number | null;
  name: string;
  description: string;
  body: string;
  kind: AgentNoteKind;
  base_version: number | null;
}

export interface AgentMemoryImported {
  created: number;
  updated: number;
  /** Файлов, совпавших с заметкой слово в слово. */
  same: number;
  /** Файл и причина, по которой он не загружен. */
  skipped: [string, string][];
}

export type AgentItem =
  | { kind: "user"; id: number; text: string; at_ms: number | null }
  | { kind: "assistant"; id: number; text: string; steps: AgentStep[] }
  | { kind: "turn_end"; end: AgentTurnEnd; steps: number; tool_calls: number; ms: number; model: string | null; input_tokens: number | null; error: string | null };

export type AgentTurnEnd = "answer" | "step_limit" | "time_limit" | "cancelled" | "repeated_errors" | "refusal" | "truncated" | "model_error";

export interface AgentHint {
  title: string;
  from: string | null;
  at_ms: number | null;
}

export interface AgentConversationView {
  conversation: AgentConversation;
  items: AgentItem[];
  /** Ключ — `вид:номер` предмета шага. */
  hints: Record<string, AgentHint>;
  /** Письмо → ждёт владельца, открыто им, уже ушло из ждущих. */
  drafts: Record<string, "waiting" | "opened" | "gone">;
  /** Заметки, в которые писали шаги: какая у них версия сейчас и какие записи агента отменены. */
  notes: Record<number, { name: string; version: number; deleted: boolean; undone: number[] }>;
  /** Напоминания, которые ставили или отменяли шаги: что с ними сейчас; удалённого здесь нет. */
  schedules: Record<number, AgentSchedule["state"]>;
  /** Ход идёт в этой программе: его можно остановить. */
  stoppable: boolean;
}

export interface AgentDraftMarks {
  conversation: number;
  marks: AgentMark[];
  sources: AgentSource[];
}

export type AgentDraftDecision = "remove_and_send" | "send_as_is" | "back";

/** Событие хода агента: в нём нет писем — ленту окно читает из базы. */
export type AgentEvent = { conversation: number } & (
  | { type: "turn_start" }
  | { type: "thinking"; step: number }
  | { type: "text"; text: string }
  | { type: "reasoning"; text: string }
  | { type: "usage"; step: number; input_tokens: number | null; output_tokens: number | null; ms: number }
  | { type: "changed" }
  | { type: "guard"; text: string }
  | { type: "notice"; text: string }
  | { type: "turn_end"; end: AgentTurnEnd; error: string | null }
  | { type: "failed"; error: string }
);

/** События хода агента — окну «Агент». Возвращает функцию отписки. */
export function onAgentEvent(cb: (e: AgentEvent) => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<AgentEvent>("agent-event", (e) => cb(e.payload));
}

/** Память агента изменилась (запись агента, правка в окне, загрузка из файлов) — окну «Агент». */
export function onAgentMemoryChanged(cb: () => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<void>("agent-memory-changed", () => cb());
}

/** Напоминания агента изменились (поставлено, отменено, сработало) — окну «Агент». */
export function onAgentSchedulesChanged(cb: () => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<void>("agent-schedules-changed", () => cb());
}

/** Окно «Агент» просят показать разговор (щелчок по уведомлению о выполненном напоминании). */
export function onAgentOpenConversation(cb: (conversation: number) => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<number>("agent-open-conversation", (e) => cb(e.payload));
}

/** Настройки агента изменились (вкладка «ИИ»). Возвращает функцию отписки. */
export function onAgentSettingsChanged(cb: () => void): Promise<UnlistenFn> {
  return listen<void>("agent-settings-changed", () => cb());
}

/** Имя встроенного агента в отметке письма (`origin`): у его писем есть пометки в базе агента. */
export const BUILTIN_AGENT = "Агент AIOWA";

// --- ИИ ----------------------------------------------------------------------------------------

/** Протокол подключения: Messages API Anthropic или OpenAI-совместимый (OpenAI, vLLM, Ollama, LM Studio). */
export type AiProviderKind = "anthropic" | "openai";
/** Где модель: этот компьютер, свой сервер в сети, облако. */
export type AiPlace = "local" | "own_server" | "cloud";
/** Режим приватности: любые модели или только свои (без облака). */
export type AiMode = "any" | "own_only";

export interface AiProfile {
  id: string;
  name: string;
  kind: AiProviderKind;
  base_url: string;
  model: string;
  timeout_s: number;
  own_server: boolean;
  /** Дополнительные поля запроса (JSON-объект текстом) — у OpenAI-совместимых. */
  extra: string;
  has_key: boolean;
  place: AiPlace;
  /** Адрес API, куда пойдёт шлюз (с `/v1` у OpenAI-совместимых). */
  api_base: string;
}

export interface AiSettings {
  enabled: boolean;
  mode: AiMode;
  profiles: AiProfile[];
  advice_profile: string | null;
  parse_profile: string | null;
}

/** `null` у назначения — снять его; отсутствие поля — не менять. */
export interface AiSettingsPatch {
  enabled?: boolean;
  mode?: AiMode;
  advice_profile?: string | null;
  parse_profile?: string | null;
}

export interface AiProfileInput {
  id: string | null;
  name: string;
  kind: AiProviderKind;
  base_url: string;
  model: string;
  timeout_s: number;
  own_server: boolean;
  extra: string;
}

export interface AiModel {
  id: string;
  name: string | null;
  context: number | null;
}

export interface AiTest {
  models: AiModel[];
  models_error: string | null;
  model_listed: boolean | null;
  reply: string | null;
  reply_error: string | null;
  first_ms: number | null;
  total_ms: number | null;
  stop: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  served_model: string | null;
}

export interface AiCall {
  at_ms: number;
  feature: string;
  profile_id: string;
  host: string;
  place: AiPlace;
  model: string;
  input_tokens: number | null;
  output_tokens: number | null;
  duration_ms: number;
  outcome: string;
}

export interface AiUsage {
  profile_id: string;
  model: string;
  place: AiPlace;
  calls: number;
  input_tokens: number;
  output_tokens: number;
}

/** Доступность «Совета» (docs/ai-layer-design.md § 4). */
export interface AiAdviceStatus {
  available: boolean;
  reason: string | null;
  profile_name: string | null;
  model: string | null;
  place: AiPlace | null;
}

export type AdviceKind = "reply" | "reply_all" | "forward";
export type AdviceTone = "shorter" | "longer" | "softer" | "formal";

export interface AdviceRequest {
  request_id: string;
  kind: AdviceKind;
  reference_item_pk: number;
  direction: string;
  tones: AdviceTone[];
  typed_text: string;
}

export interface AdvicePreview {
  system: string;
  user: string;
  chars: number;
  truncated: boolean;
}

/** Письмо, на которое модель может сослаться: номер и подпись чипа. */
export interface AdviceRef {
  id: number;
  label: string;
}

export type AdviceEvent =
  | { type: "context"; messages: AdviceRef[]; truncated: boolean; chars: number }
  | { type: "text"; text: string }
  | { type: "done"; stop: string; cited: number[]; unverified: string[]; input_tokens: number | null; output_tokens: number | null; ms: number };

export interface AiJournal {
  recent: AiCall[];
  /** Итоги за 30 дней по подключению и модели. */
  month: AiUsage[];
}

/** Вид данных, который можно открыть агентам; `drafts` — не чтение, а разрешение готовить письма. */
export type McpGroup = "mail" | "attachments" | "calendar" | "contacts" | "drafts";

/** Обращение агента: инструмент, клиент и сколько отдано — без запроса и без текста писем. */
export interface McpCall {
  at_ms: number;
  tool: string;
  client: string;
  items: number;
  chars: number;
  duration_ms: number;
  /** ok | disabled | denied | invalid | not_found | error */
  outcome: string;
}

/** Вложение, выгруженное агенту файлом в папку выгрузки. */
export interface McpExport {
  at_ms: number;
  /** Имя файла в папке выгрузки. */
  name: string;
  path: string;
  size: number;
  client: string;
}

export interface McpSettings {
  enabled: boolean;
  groups: McpGroup[];
  /** Режим «Только свои»: включить доступ нельзя. */
  blocked_by_mode: boolean;
  /** Путь к исполняемому файлу AIOWA для конфига клиента (запуск с ключом --mcp). */
  command: string;
  /** Распознавать ли сканы во вложениях (страницы PDF без текста, фотографии документов). */
  ocr: boolean;
  /** Языки распознавания Windows (`ru+en-US`); null — распознавать на этом компьютере нечем. */
  ocr_language: string | null;
  /** Распознавать ли сканы заранее, в фоне: письмо находится поиском по словам из скана. */
  ocr_background: boolean;
  /** За сколько последних месяцев фоновое распознавание берёт письма. */
  ocr_months: number;
  /** Сколько скачанных вложений ждёт фонового распознавания. */
  ocr_waiting: number;
  /** У скольких вложений есть распознанные страницы. */
  ocr_recognized: number;
  /** Папка выгрузки вложений для агента; null — не выбрана, выгрузка не работает. */
  export_dir: string | null;
  /** Сколько дней хранятся выгруженные файлы. */
  export_keep_days: number;
  /** Последние выгрузки, свежие первыми. */
  exports: McpExport[];
  /** Показывать ли агенту страницы вложений картинками. */
  page_pictures: boolean;
  recent: McpCall[];
  month_calls: number;
  month_items: number;
  month_chars: number;
}

export interface McpSettingsPatch {
  enabled?: boolean;
  groups?: McpGroup[];
  ocr?: boolean;
  ocr_background?: boolean;
  ocr_months?: number;
  export_keep_days?: number;
  page_pictures?: boolean;
}

/**
 * Подписка на запрос закрытия окна (крестик, Alt+F4) при поднятом windowCloseGuard. Только своего
 * окна: бэкенд шлёт вопрос окну с несохранённым письмом (`emit_to`), а общая подписка ловила бы и
 * вопросы окнам писем и черновиков (п. 32). Возвращает функцию отписки.
 */
export function onCloseRequested(cb: () => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<void>("close-requested", () => cb());
}

/**
 * Композер отдельного окна (п. 32) закрылся с причиной `reason` («sent», «draft», «discard», «local»):
 * главное окно синхронизирует «Отправленные» и «Черновики» и показывает итог, как после своего композера.
 */
export function composeFinished(reason: string): Promise<void> {
  return emitTo("main", "compose-finished", reason);
}

/** Подписка главного окна на итог композера отдельного окна. Возвращает функцию отписки. */
export function onComposeFinished(cb: (reason: string) => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<string>("compose-finished", (e) => cb(e.payload));
}

/** Окно черновика закрылось (п. 32): локальные черновики главного окна стоит перечитать. Возвращает функцию отписки. */
export function onLocalDraftsChanged(cb: () => void): Promise<UnlistenFn> {
  return getCurrentWebviewWindow().listen<void>("local-drafts-changed", () => cb());
}

/**
 * Заготовка композера из локального черновика: по виду письма (оригинал удалён — как новое письмо),
 * поверх — сохранённые текст, тема и получатели. Письмо агента при первом открытии окно забирает
 * себе (compose_local_claim): с этого момента агент его не правит.
 */
export async function contextFromLocal(d: LocalDraft, attempt = 1): Promise<ComposeContext> {
  let ctx: ComposeContext;
  try {
    ctx = await api.composeContext(d.kind, d.reference_item_pk);
  } catch (e) {
    console.warn("compose_context для локального черновика:", errorMessage(e));
    ctx = await api.composeContext("new", null);
    // Ответ или пересылка уже на сервере: вид и оригинал остаются, чтобы сохранение не заменило
    // тело с цитатой одним новым текстом, а сказало, что цитату не собрать.
    if (d.draft_server_id && d.kind !== "new") ctx = { ...ctx, kind: d.kind, reference_item_pk: d.reference_item_pk };
  }
  // Письмо агента открывается впервые: в базе один его текст. Подпись добавляется здесь, как у
  // своего письма, отметка меняется, и письмо сразу пишется в базу таким, каким его увидит автор.
  // Запись — с проверкой, что агент не поправил письмо после того, как окно его прочитало: тогда
  // редактор собирается заново из свежего, а не открывается со старым текстом.
  if (d.origin?.startsWith(AGENT_NEW)) {
    const s = ctx.signature.auto_add ? ctx.signature.html.trim() : "";
    const text = d.body_html.trim() || "<div><br></div>";
    const body = s ? `${text}<div><br></div><div><br></div>${s}` : text;
    const opened: LocalDraft = { ...d, origin: `mcp:${d.origin.slice(AGENT_NEW.length)}`, body_html: body, to: d.to.length ? d.to : ctx.to, cc: d.cc.length ? d.cc : ctx.cc, subject: d.subject || ctx.subject };
    const newer = await api.composeLocalClaim(opened, d.updated_ms);
    if (newer) {
      if (attempt >= CLAIM_TRIES) throw new Error("Агент правит это письмо прямо сейчас — открой его ещё раз");
      return contextFromLocal(newer, attempt + 1);
    }
    return { ...ctx, to: opened.to, cc: opened.cc, bcc: opened.bcc, subject: opened.subject, body_html: body, importance: opened.importance ?? "Normal", restore: opened };
  }
  return { ...ctx, to: d.to, cc: d.cc, bcc: d.bcc, subject: d.subject, body_html: d.body_html, importance: d.importance ?? "Normal", restore: d };
}

/** Подписка на ход синхронизации. Возвращает функцию отписки. */
export function onSyncProgress(cb: (status: SyncStatus) => void): Promise<UnlistenFn> {
  return listen<SyncStatus>("sync-progress", (e) => cb(e.payload));
}

/**
 * Событие `sync-live` (src-tauri/src/live.rs): что записано в базу по ходу прогона с прошлого
 * события — дерево папок и папки, в которых записаны письма. Приходит не чаще раза в 2,5 с.
 */
export interface SyncLive {
  folders: boolean;
  folder_pks: number[];
}

/** Подписка на записи в базу по ходу синхронизации (живое окно). Возвращает функцию отписки. */
export function onSyncLive(cb: (ev: SyncLive) => void): Promise<UnlistenFn> {
  return listen<SyncLive>("sync-live", (e) => cb(e.payload));
}

/** Подписка на изменения писем после команд записи. Возвращает функцию отписки. */
export function onItemsChanged(cb: (ev: ItemsChanged) => void): Promise<UnlistenFn> {
  return listen<ItemsChanged>("items-changed", (e) => cb(e.payload));
}

/** Подписка на отказ сервера по отложенному действию (после окна отмены). Возвращает функцию отписки. */
export function onWriteFailed(cb: (ev: WriteFailed) => void): Promise<UnlistenFn> {
  return listen<WriteFailed>("write-failed", (e) => cb(e.payload));
}

/** Подписка на изменения дерева папок (создание, переименование, удаление, синхронизация иерархии). Возвращает функцию отписки. */
export function onFoldersChanged(cb: () => void): Promise<UnlistenFn> {
  return listen<void>("folders-changed", () => cb());
}

/** Подписка на состояние канала уведомлений. Возвращает функцию отписки. */
export function onNotifyStatus(cb: (status: NotifyStatus) => void): Promise<UnlistenFn> {
  return listen<NotifyStatus>("notify-status", (e) => cb(e.payload));
}

/** Подписка на новые письма по уведомлению сервера. Возвращает функцию отписки. */
export function onNewMail(cb: (mail: NewMail) => void): Promise<UnlistenFn> {
  return listen<NewMail>("new-mail", (e) => cb(e.payload));
}

/** Событие `toast-open`: по тосту щёлкнули, окно бэкенд уже поднял; что открыть. */
export type ToastOpen =
  | { kind: "mail"; mail: NewMail }
  | { kind: "folder"; folder_pk: number | null }
  | { kind: "reminder"; calendar_pk: number; start_ms: number }
  | { kind: "agent"; conversation: number };

export function onToastOpen(cb: (t: ToastOpen) => void): Promise<UnlistenFn> {
  return listen<ToastOpen>("toast-open", (e) => cb(e.payload));
}

/** Подписка на изменения в календаре на сервере (без подробностей: окно перечитывает текущий период). */
export function onCalendarChanged(cb: () => void): Promise<UnlistenFn> {
  return listen<void>("calendar-changed", () => cb());
}

/** Личные контакты изменились после синхронизации (сколько добавлено, изменено, ушло). */
export function onContactsChanged(cb: (ev: { created: number; updated: number; deleted: number }) => void): Promise<UnlistenFn> {
  return listen<{ created: number; updated: number; deleted: number }>("contacts-changed", (e) => cb(e.payload));
}

/** В базе раздела «Организация» что-то изменилось: страница людей, порция фото, выбор списка. */
export function onOrgChanged(cb: () => void): Promise<UnlistenFn> {
  return listen("org-changed", () => cb());
}

/** Подписка на напоминания планировщика: пора показать события из списка. Возвращает функцию отписки. */
export function onReminder(cb: (ev: ReminderEvent) => void): Promise<UnlistenFn> {
  return listen<ReminderEvent>("reminder", (e) => cb(e.payload));
}

/**
 * Вид письма о встрече по классу элемента: приглашение (IPM.Schedule.Meeting.Request), отмена
 * (…Canceled), ответ участника (…Resp.Pos, …Resp.Neg, …Resp.Tent); null — обычное письмо.
 */
export function meetingKindOf(itemClass: string | null | undefined): MeetingMessageKind | null {
  const c = (itemClass ?? "").toLowerCase();
  if (!c.startsWith("ipm.schedule.meeting")) return null;
  if (c.startsWith("ipm.schedule.meeting.request")) return "request";
  if (c.startsWith("ipm.schedule.meeting.canceled") || c.startsWith("ipm.schedule.meeting.cancelled")) return "cancellation";
  if (c.startsWith("ipm.schedule.meeting.resp")) return "response";
  return "other";
}

/** Ответ участника по классу письма-ответа (…Resp.Pos/Neg/Tent); null — не ответ или класс незнаком. */
export function senderResponseOf(itemClass: string | null | undefined): ResponseType | null {
  const c = (itemClass ?? "").toLowerCase();
  if (c.startsWith("ipm.schedule.meeting.resp.pos")) return "accept";
  if (c.startsWith("ipm.schedule.meeting.resp.neg")) return "decline";
  if (c.startsWith("ipm.schedule.meeting.resp.tent")) return "tentative";
  return null;
}

/** Отправитель нового письма для строки состояния: имя, иначе адрес, иначе «(без отправителя)». */
export function newMailSender(m: NewMail): string {
  if (typeof m.from === "string") return m.from || "(без отправителя)";
  return personLabel(m.from?.name ?? null, m.from?.email ?? null) || "(без отправителя)";
}

/** Текст ошибки команды для показа пользователю: команды Tauri отклоняют промис строкой по-русски. */
export function errorMessage(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  if (e && typeof e === "object" && "message" in e && typeof (e as { message: unknown }).message === "string") return (e as { message: string }).message;
  return String(e);
}

function isImageType(contentType: string | null): boolean {
  return contentType != null && /^image\//i.test(contentType);
}

/** Инлайновая картинка: живёт в теле письма по cid, в списке файлов не показывается. */
export function isInlinePicture(a: Attachment): boolean {
  return a.is_inline && isImageType(a.content_type);
}

const PREVIEW_EXT = /\.(png|jpe?g|gif|webp|bmp|svg|ico|avif|pdf|txt|csv|log|md|html?|eml)$/i;
/** Те же типы, что у бэкенда (`preview::is_previewable`): картинки, которые рисует WebView, PDF и текст. */
const PREVIEW_TYPES = new Set([
  "image/png",
  "image/jpeg",
  "image/jpg",
  "image/pjpeg",
  "image/gif",
  "image/webp",
  "image/bmp",
  "image/svg+xml",
  "image/x-icon",
  "image/vnd.microsoft.icon",
  "image/avif",
  "application/pdf",
  "text/plain",
  "text/csv",
  "text/html",
  "message/rfc822",
]);

/**
 * Тип вложения годится для предпросмотра в окне: картинки, PDF, простой текст, CSV и HTML (как текст).
 * Как у бэкенда (`preview::resolved_type`): без Content-Type или с общим application/octet-stream —
 * по расширению имени. Окончательно решает бэкенд (`PreviewDto.previewable`, ещё и по размеру).
 */
export function isPreviewable(a: Pick<Attachment, "name" | "content_type">): boolean {
  const ct = (a.content_type ?? "").toLowerCase().split(";")[0].trim();
  if (ct && ct !== "application/octet-stream") return PREVIEW_TYPES.has(ct);
  return PREVIEW_EXT.test(a.name ?? "");
}

/** Инлайновое вложение, которое message_fetch скачает и подставит в тело: есть content_id, нет файла, тип image/* или неизвестен. */
export function needsInlineFetch(a: Attachment): boolean {
  return a.is_inline && a.content_id != null && !a.cached && (a.content_type == null || isImageType(a.content_type));
}

/**
 * Строка-ключ состояния писем беседы: состав, тела, прочитанность, число вложений в кэше и флаг.
 * Флаг входит в ключ, только если он известен у всех писем (`withFlag`): так ключ сервера и ключ окна сравнимы
 * и когда бэкенд ещё не отдаёт `is_flagged` в `conversation_key`.
 */
export function conversationKeyOf(keys: Pick<MessageKey, "item_pk" | "body_state" | "is_read" | "cached" | "is_flagged">[], withFlag = keys.every((k) => k.is_flagged !== undefined)): string {
  return keys.map((k) => `${k.item_pk}:${k.body_state}:${k.is_read ? 1 : 0}:${k.cached}${withFlag ? (k.is_flagged ? ":f" : ":-") : ""}`).join(",");
}

/** Ключ открытой беседы по уже загруженным письмам (в тех же терминах, что `conversationKey`). */
export function messagesKey(ms: Message[], withFlag = true): string {
  return conversationKeyOf(
    ms.map((m) => ({ item_pk: m.item_pk, body_state: m.body_state, is_read: m.is_read, cached: m.attachments.filter((a) => a.cached).length, is_flagged: m.is_flagged })),
    withFlag,
  );
}

/** Письму нужна догрузка с сервера: нет тела (и сервер ещё не отказывал) или не хватает инлайновых картинок. */
export function messageNeedsFetch(m: Message): boolean {
  return (m.body_html == null && m.body_state !== 2) || m.attachments.some(needsInlineFetch);
}

/** Ссылки, которые можно открывать снаружи; остальное из письма блокируется. */
export function isExternalLink(href: string): boolean {
  return /^(https?:|mailto:)/i.test(href.trim());
}

const dateFull = new Intl.DateTimeFormat("ru-RU", { day: "numeric", month: "short", year: "numeric" });
const dateShort = new Intl.DateTimeFormat("ru-RU", { day: "numeric", month: "short" });
const timeOnly = new Intl.DateTimeFormat("ru-RU", { hour: "2-digit", minute: "2-digit" });
const dateTime = new Intl.DateTimeFormat("ru-RU", { day: "numeric", month: "long", year: "numeric", hour: "2-digit", minute: "2-digit" });

/** Дата в списке: сегодня — время, в этом году — день и месяц, иначе с годом. */
export function listDate(ms: number | null): string {
  if (ms == null) return "";
  const d = new Date(ms);
  const now = new Date();
  if (d.toDateString() === now.toDateString()) return timeOnly.format(d);
  if (d.getFullYear() === now.getFullYear()) return dateShort.format(d).replace(".", "");
  return dateFull.format(d).replace(" г.", "");
}

export function fullDate(ms: number | null): string {
  return ms == null ? "" : dateTime.format(new Date(ms)).replace(" г.", "");
}

export function formatSize(bytes: number | null): string {
  if (bytes == null) return "";
  if (bytes < 1024) return `${bytes} Б`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} КБ`;
  return `${(bytes / 1024 / 1024).toFixed(1)} МБ`;
}

export function personLabel(name: string | null, email: string | null): string {
  return name || email || "";
}

/** Несколько человек одной строкой списка: у каждого два первых слова имени, дальше трёх — «+N». */
export function peopleLabel(people: readonly string[]): string {
  const names = people.map((p) => p.split(",")[0].trim().split(" ").slice(0, 2).join(" "));
  return names.length > 3 ? `${names.slice(0, 3).join(", ")} +${names.length - 3}` : names.join(", ");
}

/** Русская форма слова по числу: plural(3, "беседа", "беседы", "бесед") → «беседы». */
export function plural(n: number, one: string, few: string, many: string): string {
  const abs = Math.abs(n) % 100;
  const d = abs % 10;
  if (abs > 10 && abs < 20) return many;
  if (d === 1) return one;
  if (d >= 2 && d <= 4) return few;
  return many;
}

/** «1 беседа», «3 беседы», «12 бесед». */
export function conversationsText(n: number): string {
  return `${n.toLocaleString("ru-RU")} ${plural(n, "беседа", "беседы", "бесед")}`;
}
