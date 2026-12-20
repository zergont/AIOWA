//! `aiowa`: консольная утилита этапа 1. Вход, папки, синхронизация в локальную базу,
//! список бесед, поиск с операторами, вложения, операции записи (прочитано, флаг, перенос, удаление),
//! папки (создание, переименование, удаление, живая проверка), отправка письма, подпись из OWA,
//! подсказки адресов, справочник организации (FindPeople, ResolveNames, ExpandDL), календарь
//! (окно событий, одно событие, создание, изменение и удаление события, письмо о встрече),
//! проверка поля Reply-To, живая проверка черновиков (создание, чтение, изменение, удаление
//! вложения, удаление), проверка выборки последних писем папки (FindItem по дате).
//! Пароль хранится в диспетчере учётных данных Windows и не передаётся аргументом.

use aiowa_core::{
    AccountId, CalendarItemChanges, CalendarItemType, ComposeKind, DirectoryPerson, DraftContent, FolderChange, FolderId, FolderRef, FreeBusy, Importance, ItemId, NewCalendarItem, OutgoingAttachment, OutgoingMessage,
    Participant, PersonKind, RecipientKind, SyncState,
};
use aiowa_store::{AttachmentTodo, CalendarRow, Store, SyncFolder};
use aiowa_sync::{Engine, FolderSelection, SyncOptions};
use aiowa_transport::{new_guid, Credentials, DeleteMode, MailTransport, NotificationEvent, NotificationKind, SubscriptionRequest, TransportError, WriteResult};
use aiowa_transport_owa::{OwaConfig, OwaTransport};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use secrecy::SecretString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

fn truncate(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        out.push('…');
    }
    out
}

/// Дополняет строку пробелами до `width` символов (не байт), обрезая длинную.
fn pad(s: &str, width: usize) -> String {
    let t = truncate(s, width);
    let n = t.chars().count();
    format!("{t}{}", " ".repeat(width.saturating_sub(n)))
}

const KEYRING_SERVICE: &str = "AIOWA";

#[derive(Parser)]
#[command(name = "aiowa", version, about = "AIOWA: оффлайн клиент Exchange. Этап 1: синхронизация и поиск из консоли")]
struct Cli {
    /// Хост OWA, например mail.example.com (обязателен для всех команд, кроме db-summary)
    #[arg(long, env = "AIOWA_HOST", default_value = "", hide_default_value = true)]
    host: String,
    /// Логин как в форме OWA: DOMAIN\user или user@domain (обязателен для всех команд, кроме db-summary)
    #[arg(long, env = "AIOWA_USER", default_value = "", hide_default_value = true)]
    user: String,
    /// Путь к базе; по умолчанию %LOCALAPPDATA%\AIOWA\<host>\<user>\mail.db
    #[arg(long, env = "AIOWA_DB")]
    db: Option<PathBuf>,
    /// Часовой пояс в заголовке запросов к серверу; даты хранятся в UTC
    #[arg(long, default_value = "UTC")]
    tz: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Запросить пароль и сохранить в диспетчере учётных данных Windows
    SetPassword,
    /// Удалить сохранённый пароль
    ForgetPassword,
    /// Проверить вход: сборка сервера и число папок
    Login,
    /// Показать дерево папок с сервера
    Folders,
    /// Синхронизировать почту в локальную базу
    Sync {
        /// Глубина в днях для загрузки тел и вложений (метаданные грузятся за всё время); 0 = без ограничения
        #[arg(long, default_value_t = 90)]
        days: u32,
        /// Какие папки синхронизировать: all (все почтовые кроме служебных) или список через запятую
        /// известных имён (inbox, sentitems) и отображаемых имён
        #[arg(long, default_value = "all")]
        folders: String,
        /// Только метаданные, без тел и вложений
        #[arg(long)]
        no_bodies: bool,
        /// Не скачивать вложения
        #[arg(long)]
        no_attachments: bool,
        /// Лимит размера одного вложения, МБ
        #[arg(long, default_value_t = 25)]
        max_attachment_mb: u64,
        /// Квота кэша файлов вложений на диске, МБ (текст остаётся в базе и после вытеснения)
        #[arg(long, default_value_t = 2048)]
        cache_mb: u64,
        /// Предел пачек SyncFolderItems на папку, 0 = без предела (для проб)
        #[arg(long, default_value_t = 0)]
        pages: u32,
    },
    /// Список бесед папки, как в OWA: тема, участники, писем, непрочитанных, дата последнего
    List {
        /// Папка: известное имя (inbox, sentitems) или отображаемое
        #[arg(long, default_value = "inbox")]
        folder: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Поиск по локальной базе. Операторы: от:/from:, кому:/to:, тема:/subject:,
    /// вложение:/has:attachment, папка:/in:, после:/до: (даты), остальное ищется по словам;
    /// запрос на обычном языке («письма от Иванова за октябрь») разбирается в те же условия
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Только счётчики и время, без писем, имён и адресов: число писем, виды понятых условий
        #[arg(long)]
        stats: bool,
    },
    /// Доиндексировать начало текста писем для поиска (схема 15) — то, что приложение делает в
    /// фоне после обновления. Печатает число писем и время
    IndexPreviews {
        /// Писем в одной транзакции
        #[arg(long, default_value_t = 200)]
        batch: usize,
    },
    /// Скачать вложения одного письма с сервера (проба пути скачивания) и показать извлечённый текст
    FetchAttachments {
        /// item_pk письма в локальной базе (см. `search` или `sql`)
        #[arg(long)]
        item_pk: i64,
        #[arg(long, default_value_t = 25)]
        max_mb: u64,
    },
    /// Размер базы и покрытие по папкам
    Stats,
    /// Отладка: выполнить SELECT или PRAGMA к локальной базе и напечатать строки
    Sql { query: String },
    /// Пометить письмо прочитанным или непрочитанным на сервере (UpdateItem) и в базе
    MarkRead {
        /// item_pk письма в локальной базе
        #[arg(long)]
        item_pk: i64,
        /// true — прочитано, false — не прочитано
        #[arg(long, action = clap::ArgAction::Set)]
        read: bool,
    },
    /// Поставить или снять флаг «к исполнению» на сервере (UpdateItem) и в базе
    Flag {
        #[arg(long)]
        item_pk: i64,
        /// true — поставить, false — снять
        #[arg(long, action = clap::ArgAction::Set)]
        flagged: bool,
    },
    /// Перенести письмо в папку на сервере (MoveItem) и в базе. Без --yes-i-know только показывает, что сделает
    Move {
        #[arg(long)]
        item_pk: i64,
        /// Папка назначения: известное имя (inbox, deleteditems) или отображаемое
        #[arg(long)]
        to: String,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Удалить письмо на сервере (DeleteItem): в «Удалённые» или навсегда. Без --yes-i-know только показывает, что сделает
    Delete {
        #[arg(long)]
        item_pk: i64,
        /// Удалить навсегда (HardDelete) вместо переноса в «Удалённые»
        #[arg(long)]
        permanent: bool,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Создать почтовую папку на сервере (CreateFolder) и в базе. Без --yes-i-know только показывает, что сделает
    FolderCreate {
        /// Имя новой папки (1–255 символов, без \ / : * ? " < > |)
        #[arg(long)]
        name: String,
        /// Родитель: известное имя (inbox) или отображаемое; без флага — корень ящика
        #[arg(long)]
        parent: Option<String>,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Переименовать папку на сервере (UpdateFolder folder:DisplayName) и в базе. Служебные папки не переименовываются
    FolderRename {
        /// folder_pk папки в локальной базе (см. `sql "SELECT folder_pk, display_name FROM folders"`)
        #[arg(long)]
        folder_pk: i64,
        #[arg(long)]
        name: String,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Удалить папку с содержимым на сервере (DeleteFolder): в «Удалённые» или навсегда. Служебные папки не удаляются
    FolderDelete {
        #[arg(long)]
        folder_pk: i64,
        /// Удалить навсегда (HardDelete) вместо переноса в «Удалённые»
        #[arg(long)]
        permanent: bool,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Живая проверка операций с папками одной сессией: CreateFolder «AIOWA тест» в корне →
    /// SyncFolderHierarchy → UpdateFolder «AIOWA тест 2» → SyncFolderHierarchy → DeleteFolder
    /// HardDelete → SyncFolderHierarchy. Письма не трогаются. Без --yes-i-know только печатает план
    FolderCheck {
        /// Заодно проверить Reply-To: один GetItem (ItemPart + message:ReplyTo) по N свежим письмам
        /// «Входящих» из базы, только чтение; печатаются счётчики и форма без содержимого
        #[arg(long)]
        probe_reply_to: Option<usize>,
        /// Подтверждение: это запись в настоящий ящик
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Списки вложений писем без загруженного текста (docs/attachment-lists.md): та же очередь, что
    /// в окне, с теми же паузами. Пишет в базу строки вложений и положение прохода; текст писем и
    /// файлы не загружает. Печатает только счётчики и время
    AttachmentLists {
        /// Сколько писем обработать за запуск (0 — до конца очереди)
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        /// Писем в порции
        #[arg(long, default_value_t = 100)]
        portion: usize,
        /// Без своих пауз между порциями, для замеров: первые минут двенадцать порции идут
        /// подряд, дальше — с паузами счёта нагрузки (поток запросов без пауз через полчаса
        /// исчерпывает бюджет учётной записи, и сервер пять минут отказывает всем её сессиям —
        /// и окну, и браузерной OWA)
        #[arg(long)]
        no_pause: bool,
    },
    /// Проверка Reply-To без записи: GetItem в форме ItemPart с message:ReplyTo по свежим письмам
    /// папки; печатаются только счётчики, наличие ключа и форма значения без содержимого
    ReplyToProbe {
        /// Папка: известное имя (inbox) или отображаемое
        #[arg(long, default_value = "inbox")]
        folder: String,
        /// Сколько свежих писем взять (не больше 25 — одна пачка GetItem)
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Проба «список вложений без текста письма» без записи (docs/attachment-lists.md): GetItem
    /// только со свойством item:Attachments по письмам с вложениями, текст которых не загружен, —
    /// три формы запроса, пачки разного размера, сверка с письмами, у которых список уже есть, и
    /// для сравнения те же письма формами списка и текста; перед этим — выдача «Входящих»
    /// (FindItem, SyncFolderItems) с тем же свойством. Только счётчики, размеры и время
    AttachmentListProbe {
        /// Размеры пачек через запятую, каждая от 1 до 1000
        #[arg(long, default_value = "25,100,250,500")]
        batches: String,
    },
    /// Проверка выборки последних писем папки без записи (FindItem с IndexedPageView и сортировкой
    /// по DateTimeReceived по убыванию): формы перебираются, печатаются только ключи, счётчики,
    /// длины, порядок дат и совпадение идентификаторов с локальной базой, без содержимого
    RecentProbe {
        /// Папки через запятую: известные имена (inbox, sentitems) или отображаемые
        #[arg(long, default_value = "inbox")]
        folders: String,
        /// Писем на страницу
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Отправить новое письмо: черновик (CreateItem) → вложения (CreateAttachment) → отправка (SendItem).
    /// Без --yes-i-know только печатает план
    Send {
        /// Получатель; можно повторять флаг или перечислять адреса через запятую
        #[arg(long)]
        to: Vec<String>,
        /// Адресовать самому себе: самый частый адрес отправителя в «Отправленных» локальной базы
        #[arg(long)]
        to_self: bool,
        /// Копия; можно повторять
        #[arg(long)]
        cc: Vec<String>,
        #[arg(long)]
        subject: String,
        /// Текст письма (обычный текст, переводы строк сохраняются)
        #[arg(long)]
        body: String,
        /// Файл-вложение; можно повторять. Лимит 25 МиБ на файл и 35 МиБ всего
        #[arg(long)]
        attach: Vec<PathBuf>,
        /// Подтверждение: письмо уйдёт из настоящего ящика
        #[arg(long)]
        yes_i_know: bool,
        /// При отказе отправки оставить черновик на сервере (по умолчанию удаляется навсегда)
        #[arg(long)]
        keep_draft: bool,
    },
    /// Живая проверка черновиков одной сессией: CreateItem «[AIOWA] черновик» → CreateAttachment
    /// (маленький текстовый файл) → GetItem черновика → UpdateItem (тема, тело, получатель — свой адрес)
    /// → GetItem → DeleteAttachment → GetItem → DeleteItem HardDelete. Ничего не отправляется.
    /// Без --yes-i-know только печатает план
    DraftCheck {
        /// Между шагами синхронизировать папку «Черновики» в локальную базу (SyncFolderItems, GetItem тел,
        /// вложения) и сверить строку тестового черновика: is_draft, получатели, вложения, тело; после
        /// удаления — что строка помечена удалённой
        #[arg(long)]
        sync_drafts: bool,
        /// Подтверждение: это запись в настоящий ящик (один тестовый черновик, он удаляется навсегда)
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Живая проверка вложенного письма (docs/obkatka.md п. 30) одной сессией: CreateItem «[AIOWA]
    /// проверка п. 30» → CreateAttachment `ItemAttachment` (вложенное письмо с маркером) → GetItem
    /// черновика (что в `Attachments`) → GetAttachment с `IncludeMimeContent` (форма ответа, MIME) →
    /// загрузка обычным путём (`get_attachment`). С --send черновик уходит на свой адрес (письмо с
    /// вложенным письмом для проверки окна), без него — в «Удалённые». Без --yes-i-know только план
    ItemAttachmentCheck {
        #[arg(long)]
        send: bool,
        /// Подтверждение: это запись в настоящий ящик (тестовый черновик или письмо себе)
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Живая проверка отправки большого письма (docs/obkatka.md п. 62–63) одной сессией: CreateItem
    /// «[AIOWA] проверка п. 62» на свой адрес → UpdateItem → три CreateAttachment → сразу SendItem.
    /// Отказы по конфликту повторяет транспорт, в журнале они видны. Печатает только коды, размеры и
    /// время. Без --yes-i-know только план
    SendConflictCheck {
        /// Размер большого файла, КиБ (ещё два — 30 и 80 КиБ)
        #[arg(long, default_value_t = 3089)]
        big_kib: usize,
        /// Сколько секунд черновик лежит на сервере до UpdateItem и файлов (как после автосохранения)
        #[arg(long, default_value_t = 0)]
        age_s: u64,
        /// Писать ответом на прежнее письмо этой же пробы во «Входящих», а не новым письмом
        #[arg(long)]
        reply: bool,
        /// Между загрузкой и SendItem прочитать вложения черновика и сравнить их с файлами побайтно
        #[arg(long)]
        compare: bool,
        /// Ничего не слать, а убрать письма прежних проб из «Входящих» и «Отправленных» в «Удалённые»
        #[arg(long)]
        cleanup: bool,
        /// Подтверждение: письмо уйдёт из настоящего ящика на свой же адрес
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Показать подпись пользователя из настроек OWA (GetUserConfiguration), ничего не сохраняя
    Signature,
    /// Подсказки получателей из локальной базы по началу адреса или слова имени
    Suggest {
        /// Начало адреса или слова имени; пусто — самые частые адреса
        #[arg(default_value = "")]
        prefix: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Раздел «Организация»: люди адресного списка сервера и их фото (только чтение с сервера).
    /// С --probe — проба форм запросов: перечень списков, листание, размеры фото. С --pull —
    /// загрузка людей и фото в базу org.db рядом с --db, шагами с паузами, как это делает окно.
    /// Печатаются только счётчики, длины, коды и размеры картинок
    Org {
        /// Проба форм запросов на сервере, в базу ничего не пишется
        #[arg(long)]
        probe: bool,
        /// Проба: у скольких человек с фото проверить все размеры
        #[arg(long, default_value_t = 3)]
        probe_photos: usize,
        /// Проба: спросить у сервера число записей в каждом адресном списке
        #[arg(long)]
        probe_counts: bool,
        /// Загрузить людей выбранного списка и их фото в org.db рядом с --db
        #[arg(long)]
        pull: bool,
        /// Загрузка: не больше стольких шагов за запуск (шаг — страница людей или порция фото)
        #[arg(long, default_value_t = 200)]
        pull_steps: usize,
        /// Загрузка: взять список с этой группой сортировки (1002 — все пользователи, 1000 —
        /// глобальный список адресов); без ключа — выбранный раньше или список по умолчанию
        #[arg(long)]
        pull_group: Option<i64>,
    },
    /// Справочник организации (только чтение): FindPeople по запросу, с --resolve ещё ResolveNames,
    /// с --expand — ExpandDL. Печатает только счётчики, ключи полей, коды и длительности, без
    /// значений; найденное пишется в кэш справочника локальной базы
    Directory {
        /// Строка поиска (в вывод не печатается); без неё — первое слово имени владельца ящика из
        /// «Отправленных» локальной базы
        #[arg(long)]
        query: Option<String>,
        /// Также ResolveNames по запросу (с полными данными и без) и по адресу первой найденной
        /// записи (как карточка контакта)
        #[arg(long)]
        resolve: bool,
        /// ExpandDL по адресу списка рассылки; `first` — первый список из результатов поиска, а если
        /// его нет — первый из частых получателей локальной базы, который ResolveNames назвал списком
        #[arg(long)]
        expand: Option<String>,
        /// Повторить поиск по первым трём буквам запроса
        #[arg(long)]
        prefix3: bool,
        /// Сколько записей просить у FindPeople
        #[arg(long, default_value_t = 25)]
        max: usize,
        /// Проверить дополнительные свойства записи FindPeople (`persona:Title` и др., по одному и
        /// вместе) и форму `ContactDataShape: Default` у ResolveNames
        #[arg(long)]
        probe_shapes: bool,
        /// Проба фото и оргструктуры по первой найденной записи ящика: `Photo`, `HasPicture`,
        /// `Manager*`, `DirectReports` у ResolveNames и GET фото (`GetPersonaPhoto`,
        /// `GetUserPhoto`); печатаются только коды, формы, длины и вид картинки
        #[arg(long)]
        probe_photo: bool,
        /// Сколько кандидатов в списки рассылки из локальной базы проверять ResolveNames
        #[arg(long, default_value_t = 5)]
        dl_candidates: usize,
        /// Дополнительные запросы FindPeople для поиска списков рассылки (печатаются только
        /// счётчики); можно повторять
        #[arg(long)]
        dl_query: Vec<String>,
    },
    /// Календарь: события окна с сервера (FindItem с CalendarView) в кэш локальной базы и сводка
    /// без тем и имён; с --details N — GetItem по N-му событию списка (только чтение)
    Calendar {
        /// Начало окна: дата YYYY-MM-DD, местная полночь
        #[arg(long)]
        from: String,
        /// Конец окна (не включая): дата YYYY-MM-DD, местная полночь
        #[arg(long)]
        to: String,
        /// Какое событие списка запросить целиком (GetItem): номер с 1, `recurring` (первый экземпляр
        /// повторяющейся встречи) или `meeting` (первая встреча); через запятую — пробовать по очереди
        #[arg(long)]
        details: Option<String>,
        /// Не ходить на сервер: показать только кэш локальной базы
        #[arg(long)]
        offline: bool,
        /// Вместе с --details: запросить то же событие формой AllProperties и напечатать форму
        /// ответа без содержимого (ключи и длины) — для документации протокола
        #[arg(long)]
        probe: bool,
    },
    /// Календарь: создать событие на сервере (CreateItem CalendarItem) и перечитать окно дня в кэш.
    /// Без --yes-i-know только печатает план
    CalendarCreate {
        #[arg(long)]
        subject: String,
        /// Начало: YYYY-MM-DDTHH:MM местного времени (с --all-day — дата YYYY-MM-DD)
        #[arg(long)]
        start: String,
        /// Конец (не включая): тот же формат; с --all-day — дата следующего дня
        #[arg(long)]
        end: String,
        /// Событие на весь день: границы — местные полуночи
        #[arg(long)]
        all_day: bool,
        #[arg(long)]
        location: Option<String>,
        /// Напоминание за N минут до начала; без флага — без напоминания
        #[arg(long)]
        reminder: Option<i64>,
        /// Занятость: free, tentative, busy, oof, working_elsewhere
        #[arg(long, default_value = "busy")]
        free_busy: String,
        /// Конфиденциальность Private
        #[arg(long)]
        private: bool,
        /// Описание (обычный текст)
        #[arg(long)]
        body: Option<String>,
        /// Обязательные участники: адреса через запятую, флаг можно повторять. Сервер разошлёт приглашения!
        #[arg(long)]
        required: Vec<String>,
        /// Необязательные участники (так же)
        #[arg(long)]
        optional: Vec<String>,
        /// Подтверждение: это запись в настоящий календарь
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Календарь: изменить событие из кэша (UpdateItem по изменённым полям) и перечитать окна дней.
    /// Без --yes-i-know только печатает план
    CalendarUpdate {
        /// calendar_pk события в кэше (см. `calendar --from --to`)
        #[arg(long)]
        calendar_pk: i64,
        #[arg(long)]
        subject: Option<String>,
        /// Новое начало: YYYY-MM-DDTHH:MM местного времени (у события на весь день — дата)
        #[arg(long)]
        start: Option<String>,
        #[arg(long)]
        end: Option<String>,
        #[arg(long)]
        location: Option<String>,
        /// Снять место
        #[arg(long)]
        clear_location: bool,
        /// Напоминание за N минут
        #[arg(long)]
        reminder: Option<i64>,
        /// Выключить напоминание
        #[arg(long)]
        no_reminder: bool,
        /// Занятость: free, tentative, busy, oof, working_elsewhere
        #[arg(long)]
        free_busy: Option<String>,
        /// Разослать участникам обновление (SendToAllAndSaveCopy); без флага — SendToNone
        #[arg(long)]
        send_updates: bool,
        /// Подтверждение: это запись в настоящий календарь
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Календарь: удалить событие из кэша на сервере (DeleteItem) и из кэша. Без --yes-i-know только печатает план
    CalendarDelete {
        #[arg(long)]
        calendar_pk: i64,
        /// Навсегда (HardDelete) вместо переноса в «Удалённые»
        #[arg(long)]
        permanent: bool,
        /// Разослать участникам отмену (SendToAllAndSaveCopy); без флага — SendToNone. Только для своей встречи: у чужой сервер отправил бы организатору отказ
        #[arg(long)]
        send_cancellations: bool,
        /// Подтверждение: это запись в настоящий календарь
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Живая проверка записи в календарь одной сессией в поясе пользователя из OWA: создать
    /// «[AIOWA] проверка календаря» без участников на 09:00–09:30 (или на весь день) с местом и
    /// напоминанием 15 мин → FindItem дня → перенести на 10:00–10:45 (у всё-день — сменить тему) и
    /// сменить место → FindItem → снять место → FindItem → удалить навсегда → FindItem. Без
    /// --yes-i-know только печатает план
    CalendarCheck {
        /// Дата проверки YYYY-MM-DD; по умолчанию завтра
        #[arg(long)]
        date: Option<String>,
        /// Событие на весь день указанной даты вместо 09:00–09:30
        #[arg(long)]
        all_day: bool,
        /// После каждой записи — GetItem AllProperties с полями времени, поясов и места
        /// (расширенное свойство PidLidLocation) тестового события
        #[arg(long)]
        probe: bool,
        /// Подтверждение: это запись в настоящий календарь
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Письмо о встрече (GetItem по письму-приглашению, отмене или ответу): вид, время, свой ответ,
    /// связанное событие — только чтение, без тем и имён
    MeetingInfo {
        /// item_pk писем в локальной базе, через запятую
        #[arg(long)]
        item_pk: String,
        /// Запросить то же письмо формой AllProperties и напечатать форму ответа без содержимого
        /// (ключи и длины) — для документации протокола
        #[arg(long)]
        probe: bool,
    },
    /// Канал уведомлений: подписаться (SubscribeToNotification), читать поток ev.owa2 заданное
    /// время и печатать типы событий и счётчики (без содержимого писем), затем завершить поток
    Notify {
        /// Сколько секунд читать поток
        #[arg(long, default_value_t = 90)]
        seconds: u64,
        /// Папки для подписки на строки (RowNotification): известные имена (inbox, sentitems) или
        /// отображаемые, через запятую
        #[arg(long, default_value = "inbox")]
        folders: String,
        /// Только подписки на папки: без NewMail, Hierarchy, Unseen и Calendar
        #[arg(long)]
        rows_only: bool,
    },
    /// «Хранилище» (только чтение): квота ящика и размеры всех папок на сервере. Печатает числа,
    /// классы и известные имена папок, без отображаемых имён
    Storage,
    /// Проба очистки папки (EmptyFolder) на своей папке «[AIOWA] Очистка» с тестовыми черновиками;
    /// без --yes-i-know только печатает план
    EmptyFolderCheck {
        /// Действительно записать на сервер (папка создаётся и удаляется)
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Проба переноса папки (MoveFolder, п. 17) на своих папках «[AIOWA] Перенос …»: в соседнюю
    /// папку, в корень, в свою подпапку (ждём отказ), в «Удалённые» и обратно; без --yes-i-know
    /// только печатает план
    MoveFolderCheck {
        /// Действительно записать на сервер (папки создаются и удаляются)
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Проба записи личного контакта (§ 5r): CreatePersona «[AIOWA] Тест …» в «Контактах», правка
    /// полей по одному, перечитывание, связка ItemId → PersonaId, DeletePersonas. Без --yes-i-know
    /// только печатает план. Печатает коды, длительности и флаги, без значений
    ContactCheck {
        /// Действительно записать на сервер (тестовый контакт создаётся и удаляется)
        #[arg(long)]
        yes_i_know: bool,
    },
    /// Проба контактов Skype (только чтение): SyncFolderItems + GetItem формой AllProperties по
    /// служебным папкам `quickcontacts` и `imcontactlist`. Печатает классы, ключи ответа и
    /// счётчики (адреса, SIP, телефоны, повторы), без значений
    SkypeContacts {
        /// Папки по DistinguishedFolderId через запятую
        #[arg(long, default_value = "quickcontacts,imcontactlist")]
        folders: String,
    },
    /// Проба статусов коллег без входа в IM: SIP-адреса из FindPeople, подписка
    /// InstantMessageNotification, GetPresence, поток уведомлений; InstantMessageSignIn не вызывается.
    /// Печатает только число адресов, виды блоков и значения статусов
    Presence {
        /// Строка поиска коллег (в вывод не печатается); без неё — первое слово имени владельца ящика
        #[arg(long)]
        query: Option<String>,
        /// Сколько SIP-адресов спросить
        #[arg(long, default_value_t = 5)]
        max: usize,
        /// Сколько секунд читать поток
        #[arg(long, default_value_t = 25)]
        seconds: u64,
    },
    /// Чей ящик: адрес, MailboxGuid и имя из sessiondata.ashx (запасной путь —
    /// GetOwaUserConfiguration). Печатает только наличие и длины, не значения
    Mailbox {
        /// Снять форму ответов: имена ключей, типы и длины строк (§ 2 протокола)
        #[arg(long)]
        probe: bool,
        /// Записать личность ящика в базу (desktop.mailbox_guid, desktop.mailbox_email)
        #[arg(long)]
        record: bool,
    },
    /// Сводка базы без сети и без изменения файлов (как вкладка «Данные» окна): учётные записи,
    /// письма, последняя синхронизация, размер, есть ли личность ящика. --host и --user не нужны:
    /// база — по --db, а без --db и без учётной записи — все базы под %LOCALAPPDATA%\AIOWA
    DbSummary,
}

/// Сервер и логин нужны всем командам, кроме db-summary: та читает базу по пути без сети.
fn require_account(cli: &Cli) -> Result<()> {
    if matches!(cli.cmd, Cmd::DbSummary) {
        return Ok(());
    }
    if cli.host.trim().is_empty() {
        bail!("не задан сервер: --host или переменная AIOWA_HOST");
    }
    if cli.user.trim().is_empty() {
        bail!("не задан логин: --user или переменная AIOWA_USER");
    }
    Ok(())
}

/// Что показывает `db-summary`.
#[derive(Debug, PartialEq, Eq)]
enum SummaryTarget {
    /// Одна база: по `--db`, иначе по учётной записи (`--host` и `--user`).
    One(PathBuf),
    /// Без `--db` и без учётной записи — все базы под %LOCALAPPDATA%\AIOWA и остатки неполного
    /// удаления, как вкладка «Данные».
    All,
}

fn db_summary_target(cli: &Cli) -> SummaryTarget {
    match &cli.db {
        Some(db) => SummaryTarget::One(db.clone()),
        None if cli.host.trim().is_empty() || cli.user.trim().is_empty() => SummaryTarget::All,
        None => SummaryTarget::One(default_db_path(&cli.host, &cli.user)),
    }
}

/// Наличие и длина значения без самого значения.
fn presence(v: Option<&str>) -> String {
    v.map(|s| format!("есть ({} симв.)", s.chars().count())).unwrap_or_else(|| "нет".into())
}

/// `aiowa db-summary`: сводка одной базы по пути, без сети и без изменения файлов. GUID, адрес и
/// логины — только наличием и длиной, путь — как есть.
fn print_db_summary(db_path: &std::path::Path) -> Result<()> {
    let started = std::time::Instant::now();
    let s = aiowa_store::read_summary(db_path)?;
    let id = s.identity();
    println!(
        "База {}: учётных записей {}, писем {}, последняя синхронизация {}, база {:.1} МБ, кэш вложений {:.1} МБ, GUID {}, адрес {}; прочитано за {} мс",
        db_path.display(),
        s.accounts.len(),
        s.items,
        s.last_sync_ms.map(|ms| fmt_date(jiff::Timestamp::from_millisecond(ms).ok())).unwrap_or_else(|| "нет".into()),
        s.db_bytes as f64 / 1e6,
        s.cache_bytes as f64 / 1e6,
        presence(id.mailbox_guid.as_deref()),
        presence(id.email.as_deref()),
        started.elapsed().as_millis()
    );
    for (i, a) in s.accounts.iter().enumerate() {
        println!(
            "  учётная запись {}: сервер {}, логин {} симв. (без домена {} симв.), писем {}, GUID {}, адрес {}",
            i + 1,
            a.host,
            a.login.chars().count(),
            aiowa_store::login_key(&a.login).chars().count(),
            a.items,
            presence(a.identity.mailbox_guid.as_deref()),
            presence(a.identity.email.as_deref())
        );
    }
    Ok(())
}

/// `aiowa mailbox`: вход, сведения о ящике, форма ответов (по `--probe`), выход — всегда.
async fn mailbox_command(cli: &Cli, db_path: &std::path::Path, probe: bool, record: bool) -> Result<()> {
    use aiowa_transport_owa::protocol::json_shape;
    let t = connect(cli).await?;
    let result = async {
        if probe {
            match t.session_data_value().await {
                Ok(v) => {
                    let keys = |p: &str| v.pointer(p).and_then(serde_json::Value::as_object).map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
                    println!("sessiondata.ashx: разделы {:?}", keys(""));
                    println!("owaUserConfig: ключи {:?}", keys("/owaUserConfig"));
                    match v.pointer("/owaUserConfig/SessionSettings") {
                        Some(ss) => println!("SessionSettings: {}", json_shape(ss, 1)),
                        None => println!("SessionSettings: нет"),
                    }
                }
                Err(e) => println!("sessiondata.ashx: ошибка {e}"),
            }
            match t.owa_user_configuration_value().await {
                Ok(v) => {
                    let top = v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
                    println!("GetOwaUserConfiguration: ключи {top:?}");
                    for p in ["/SessionSettings", "/Body/SessionSettings", "/owaUserConfig/SessionSettings"] {
                        if let Some(ss) = v.pointer(p) {
                            println!("GetOwaUserConfiguration{p}: {}", json_shape(ss, 1));
                        }
                    }
                }
                Err(e) => println!("GetOwaUserConfiguration: ошибка {e}"),
            }
        }
        let info = t.mailbox_info().await.map_err(|e| anyhow!("сведения о ящике не получены: {e}"))?;
        println!("Ящик: адрес {}, MailboxGuid {}, имя {}", presence(info.email.as_deref()), presence(info.mailbox_guid.as_deref()), presence(info.display_name.as_deref()));
        if record {
            let store = Store::open(db_path)?;
            let account = store.resolve_account(&cli.host, &cli.user)?;
            let before = store.mailbox_identity(account)?;
            match (&before.mailbox_guid, &info.mailbox_guid) {
                (Some(a), Some(b)) if a != b => bail!("в базе записан GUID другого ящика: личность не перезаписана"),
                _ => {}
            }
            store.set_mailbox_identity(account, &aiowa_store::MailboxIdentity { mailbox_guid: info.mailbox_guid.clone(), email: info.email.clone() })?;
            let s = aiowa_store::read_summary(db_path)?;
            println!("Записано в базу {}: учётных записей {}, писем {}, GUID {}, адрес {}", db_path.display(), s.accounts.len(), s.items, presence(s.identity().mailbox_guid.as_deref()), presence(s.identity().email.as_deref()));
        }
        Ok(())
    }
    .await;
    t.logoff().await.ok();
    println!("Выход из сессии выполнен");
    result
}

/// Событие канала одной строкой без содержимого: вид, папка по имени, длины полей.
fn describe_event(ev: &NotificationEvent, folder_names: &std::collections::HashMap<String, String>) -> String {
    let folder_name = |f: &Option<FolderId>| f.as_ref().map(|f| folder_names.get(&f.id).cloned().unwrap_or_else(|| format!("папка {} символов", f.id.len()))).unwrap_or_else(|| "папка не указана".into());
    match ev {
        NotificationEvent::FolderRows { folder, event_type, .. } => format!("FolderRows: {}, EventType {}", folder_name(folder), if event_type.is_empty() { "?" } else { event_type }),
        NotificationEvent::NewMail { item_id, folder, from, subject, preview, is_read, .. } => format!(
            "NewMail: ItemId {}, {}, отправитель {}, тема {} символов, превью {} символов, is_read {:?}",
            item_id.as_ref().map(|i| format!("{} символов", i.id.len())).unwrap_or_else(|| "нет".into()),
            folder_name(folder),
            match from {
                Some(p) => format!("{}{}", if p.name.is_some() { "имя" } else { "" }, if p.email.is_some() { "+адрес" } else { "" }),
                None => "нет".into(),
            },
            subject.as_ref().map(|s| s.chars().count()).unwrap_or(0),
            preview.as_ref().map(|s| s.chars().count()).unwrap_or(0),
            is_read
        ),
        NotificationEvent::Hierarchy { folder, event_type, .. } => format!("Hierarchy: {}, EventType {}", folder_name(folder), if event_type.is_empty() { "?" } else { event_type }),
        NotificationEvent::Unseen { count, .. } => format!("Unseen: счётчик {:?}", count),
        NotificationEvent::Calendar { folder, .. } => format!("Calendar: {}", folder_name(folder)),
        NotificationEvent::KeepAlive => "KeepAlive".into(),
        NotificationEvent::Reload => "Reload (подписки потеряны)".into(),
        NotificationEvent::InstantMessage { payload_type, presences, .. } => format!("InstantMessage {payload_type}: статусов {}", presences.len()),
        NotificationEvent::Unknown { raw_kind } => format!("Unknown: {raw_kind}"),
    }
}

/// Проба «Хранилища» (`aiowa storage`, только чтение): квота ящика из `sessiondata.ashx` и размеры
/// всех папок (`FindFolder` с `PR_MESSAGE_SIZE_EXTENDED`). Имён папок не печатает — только
/// известные (`inbox`, `deleteditems`, …), классы, числа и размеры.
async fn storage_probe(t: &OwaTransport, store: &Store, account: AccountId) -> Result<()> {
    match t.mailbox_quota().await {
        Ok(q) => println!("Квота (SessionSettings): QuotaUsed {:?}, QuotaWarning {:?}, QuotaSend {:?}", q.used, q.warning, q.send),
        Err(e) => println!("Квота: отказ {}", transport_error_code(&e)),
    }
    let started = std::time::Instant::now();
    let sizes = t.folder_sizes().await.map_err(|e| anyhow!("FindFolder: {e}"))?;
    let known: std::collections::HashMap<String, String> = store.list_folders(account)?.into_iter().filter_map(|(_, f)| f.distinguished.map(|d| (f.id.id, d))).collect();
    let with_size = sizes.iter().filter(|f| f.size_bytes.is_some()).count();
    let total: i64 = sizes.iter().filter_map(|f| f.size_bytes).sum();
    let items: i64 = sizes.iter().filter_map(|f| f.total_count).sum();
    println!(
        "FindFolder Deep: {} мс, папок {}, с размером {}, сумма размеров {:.1} МБ, элементов {}",
        started.elapsed().as_millis(),
        sizes.len(),
        with_size,
        total as f64 / 1_048_576.0,
        items
    );
    let mut top: Vec<_> = sizes.iter().filter(|f| f.size_bytes.is_some()).collect();
    top.sort_by_key(|f| std::cmp::Reverse(f.size_bytes));
    for f in top.iter().take(10) {
        println!(
            "  {:<14} {:<26} элементов {:>7}, {:>9.1} МБ",
            known.get(&f.id).map(String::as_str).unwrap_or("—"),
            f.folder_class.as_deref().unwrap_or("?"),
            f.total_count.unwrap_or(0),
            f.size_bytes.unwrap_or(0) as f64 / 1_048_576.0
        );
    }
    Ok(())
}

const EMPTY_CHECK_NAME: &str = "[AIOWA] Очистка";

/// Черновик «[AIOWA] …» без адресатов прямо в папку `folder` (`CreateItem SaveOnly`): ничего не уходит.
async fn test_draft_in(t: &OwaTransport, folder: &FolderId, n: usize) -> Result<()> {
    use aiowa_transport_owa::protocol;
    let msg = aiowa_core::OutgoingMessage { to: vec![], cc: vec![], bcc: vec![], subject: format!("[AIOWA] проверка очистки {n}"), body_html: "<p>[AIOWA] тестовый черновик, его можно удалить</p>".into(), importance: aiowa_core::Importance::Normal };
    let mut body = protocol::create_item_body(&aiowa_core::ComposeKind::New, &msg);
    body["SavedItemFolderId"] = protocol::target_folder_json(&FolderRef::Id(folder.clone()));
    t.call("CreateItem", protocol::V_2017, body).await.map_err(|e| anyhow!("CreateItem в тестовую папку: {e}"))?;
    Ok(())
}

/// Число элементов и родитель папки по `FindFolder` (папки нет — `None`).
async fn folder_state(t: &OwaTransport, id: &str) -> Result<Option<(i64, Option<String>)>> {
    let sizes = t.folder_sizes().await.map_err(|e| anyhow!("FindFolder: {e}"))?;
    Ok(sizes.into_iter().find(|f| f.id == id).map(|f| (f.total_count.unwrap_or(0), f.parent_id)))
}

/// Проба очистки папки (`aiowa empty-folder-check --yes-i-know`, пп. 15–16): своя папка
/// «[AIOWA] Очистка» с тестовыми черновиками; `EmptyFolder MoveToDeletedItems` без подпапок, затем
/// `SoftDelete` вместе с подпапкой; папка удаляется навсегда. Два тестовых черновика остаются в
/// «Удалённых». Печатает коды, числа и длительности.
async fn empty_folder_check(t: &OwaTransport, store: &Store, account: AccountId) -> Result<()> {
    if store.resolve_folder(account, EMPTY_CHECK_NAME)?.is_some() {
        bail!("папка «{EMPTY_CHECK_NAME}» уже есть в ящике: удалите её");
    }
    let deleted_id = store.folder_by_distinguished(account, "deleteditems")?.map(|(_, id)| id);
    let folder = t.create_folder(&FolderRef::Distinguished(aiowa_core::DistinguishedFolder::MsgFolderRoot), EMPTY_CHECK_NAME).await.map_err(|e| anyhow!("CreateFolder: {e}"))?;
    println!("CreateFolder «{EMPTY_CHECK_NAME}»: Ok");
    let outcome = async {
        test_draft_in(t, &folder, 1).await?;
        test_draft_in(t, &folder, 2).await?;
        println!("  черновиков в папке: {:?}", folder_state(t, &folder.id).await?.map(|s| s.0));
        let started = std::time::Instant::now();
        match t.empty_folder(&folder, "MoveToDeletedItems", false).await {
            Ok(()) => println!("EmptyFolder MoveToDeletedItems: Ok за {} мс, в папке осталось {:?}", started.elapsed().as_millis(), folder_state(t, &folder.id).await?.map(|s| s.0)),
            Err(e) => println!("EmptyFolder MoveToDeletedItems: отказ {}", transport_error_code(&e)),
        }
        let sub = t.create_folder(&FolderRef::Id(folder.clone()), "вложенная").await.map_err(|e| anyhow!("CreateFolder подпапки: {e}"))?;
        test_draft_in(t, &sub, 3).await?;
        test_draft_in(t, &folder, 4).await?;
        println!("  в папке {:?}, в подпапке {:?}", folder_state(t, &folder.id).await?.map(|s| s.0), folder_state(t, &sub.id).await?.map(|s| s.0));
        let started = std::time::Instant::now();
        match t.empty_folder(&folder, "SoftDelete", true).await {
            Ok(()) => {
                let sub_after = folder_state(t, &sub.id).await?;
                println!(
                    "EmptyFolder SoftDelete с подпапками: Ok за {} мс, в папке {:?}, подпапка {}",
                    started.elapsed().as_millis(),
                    folder_state(t, &folder.id).await?.map(|s| s.0),
                    match &sub_after {
                        None => "удалена".to_string(),
                        Some((_, parent)) if parent.is_some() && parent.as_deref() == deleted_id.as_deref() => "в «Удалённых»".to_string(),
                        Some(_) => "ОСТАЛАСЬ".to_string(),
                    }
                );
            }
            Err(e) => println!("EmptyFolder SoftDelete с подпапками: отказ {}", transport_error_code(&e)),
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    match t.delete_folder(&folder, true).await {
        Ok(()) => println!("DeleteFolder HardDelete тестовой папки: Ok"),
        Err(e) => println!("DeleteFolder HardDelete: {e} — папка «{EMPTY_CHECK_NAME}» осталась в ящике!"),
    }
    outcome
}

const MOVE_CHECK_NAME: &str = "[AIOWA] Перенос";
const MOVE_CHECK_TARGET: &str = "[AIOWA] Перенос цель";
const MOVE_CHECK_CONTROL: &str = "[AIOWA] Перенос контроль";
const MOVE_CHECK_ONCE: &str = "[AIOWA] Перенос 2";

/// Проба переноса папки (`aiowa move-folder-check --yes-i-know`, п. 17): свои папки «[AIOWA] Перенос»
/// (с черновиком и подпапкой) и «[AIOWA] Перенос цель» в корне ящика; `MoveFolder` в соседнюю папку
/// (и что показала синхронизация иерархии), обратно в корень, в собственную подпапку (ждём отказ),
/// в «Удалённые» (`DeleteFolder MoveToDeletedItems`, как удаляет окно) и восстановление оттуда
/// `MoveFolder` в корень; обе папки с черновиком удаляются навсегда. Печатает коды, числа и
/// длительности.
async fn move_folder_check(t: &OwaTransport, store: &Store, account: AccountId) -> Result<()> {
    for name in [MOVE_CHECK_NAME, MOVE_CHECK_TARGET, MOVE_CHECK_CONTROL, MOVE_CHECK_ONCE] {
        if store.resolve_folder(account, name)?.is_some() {
            bail!("папка «{name}» уже есть в ящике: удалите её");
        }
    }
    let root_id = store.msgfolderroot_server_id(account)?;
    let deleted_id = store.folder_by_distinguished(account, "deleteditems")?.map(|(_, id)| id);
    let root = FolderRef::Distinguished(aiowa_core::DistinguishedFolder::MsgFolderRoot);
    let mut created: Vec<FolderId> = Vec::new();
    for name in [MOVE_CHECK_TARGET, MOVE_CHECK_CONTROL, MOVE_CHECK_ONCE, MOVE_CHECK_NAME] {
        match t.create_folder(&root, name).await {
            Ok(id) => created.push(id),
            Err(e) => {
                for id in &created {
                    t.delete_folder(id, true).await.ok();
                }
                bail!("CreateFolder «{name}»: {e}");
            }
        }
    }
    let (target, control, once, folder) = (created[0].clone(), created[1].clone(), created[2].clone(), created[3].clone());
    println!("CreateFolder четырёх тестовых папок «[AIOWA] Перенос …» в корне: Ok");
    let label = |p: Option<&str>| -> &'static str {
        match p {
            Some(p) if p == target.id => "в «цели»",
            Some(p) if Some(p) == root_id.as_deref() => "в корне ящика",
            Some(p) if Some(p) == deleted_id.as_deref() => "в «Удалённых»",
            Some(_) => "у ДРУГОГО родителя",
            None => "без родителя",
        }
    };
    // Где папка и на месте ли её подпапка и черновик — по `FindFolder`.
    let state = |id: FolderId, sub: Option<FolderId>| async move {
        let sizes = t.folder_sizes().await.map_err(|e| anyhow!("FindFolder: {e}"))?;
        let me = sizes.iter().find(|f| f.id == id.id);
        let sub_ok = sub.map(|s| sizes.iter().any(|f| f.id == s.id && f.parent_id.as_deref() == Some(id.id.as_str())));
        Ok::<String, anyhow::Error>(match me {
            None => "папки НЕТ в FindFolder".into(),
            Some(f) => format!(
                "{}, элементов {}{}",
                label(f.parent_id.as_deref()),
                f.total_count.unwrap_or(0),
                match sub_ok {
                    Some(true) => ", подпапка на месте",
                    Some(false) => ", подпапка ПОТЕРЯЛАСЬ",
                    None => "",
                }
            ),
        })
    };
    let same = |a: &FolderId, b: &FolderId| format!("Id {}, ChangeKey {}", if a.id == b.id { "тот же" } else { "ДРУГОЙ" }, if a.change_key == b.change_key { "тот же" } else { "новый" });
    let outcome = async {
        for f in [&control, &once] {
            test_draft_in(t, f, 1).await?;
            t.create_folder(&FolderRef::Id(f.clone()), "вложенная").await.map_err(|e| anyhow!("CreateFolder подпапки: {e}"))?;
        }
        test_draft_in(t, &folder, 1).await?;
        let sub = t.create_folder(&FolderRef::Id(folder.clone()), "вложенная").await.map_err(|e| anyhow!("CreateFolder подпапки: {e}"))?;
        let pre = refresh_hierarchy(t, store, account).await?;
        println!("  SyncFolderHierarchy до переноса: изменений {}; {}", pre.len(), state(folder.clone(), Some(sub.clone())).await?);
        let once_now = match t.move_folder(&once, &FolderRef::Id(target.clone())).await {
            Ok(id) => id,
            Err(e) => {
                println!("MoveFolder «{MOVE_CHECK_ONCE}» в «цель»: отказ {}", transport_error_code(&e));
                once.clone()
            }
        };
        let mut current = folder.clone();

        let started = std::time::Instant::now();
        match t.move_folder(&current, &FolderRef::Id(target.clone())).await {
            Ok(id) => {
                println!("MoveFolder в соседнюю папку: Ok за {} мс; {}; {}", started.elapsed().as_millis(), same(&id, &current), state(id.clone(), Some(sub.clone())).await?);
                current = id;
                let changes = refresh_hierarchy(t, store, account).await?;
                let seen = changes.iter().rev().find_map(|c| match c {
                    FolderChange::Create(f) | FolderChange::Update(f) if f.id.id == current.id => Some((if matches!(c, FolderChange::Create(_)) { "Create" } else { "Update" }, label(f.parent_id.as_ref().map(|p| p.id.as_str())))),
                    FolderChange::Delete(fid) if fid.id == current.id => Some(("Delete", "")),
                    _ => None,
                });
                println!("  SyncFolderHierarchy после переноса: изменений {}, папка: {}", changes.len(), seen.map(|(k, l)| format!("{k} {l}")).unwrap_or_else(|| "НЕ упомянута".into()));
            }
            Err(e) => println!("MoveFolder в соседнюю папку: отказ {}", transport_error_code(&e)),
        }

        let started = std::time::Instant::now();
        match t.move_folder(&current, &root).await {
            Ok(id) => {
                println!("MoveFolder в корень (msgfolderroot): Ok за {} мс; {}; {}", started.elapsed().as_millis(), same(&id, &current), state(id.clone(), Some(sub.clone())).await?);
                current = id;
            }
            Err(e) => println!("MoveFolder в корень: отказ {}", transport_error_code(&e)),
        }

        let started = std::time::Instant::now();
        match t.move_folder(&current, &FolderRef::Id(sub.clone())).await {
            Ok(id) => {
                println!("MoveFolder в собственную подпапку: ПРИНЯТ за {} мс (!); {}", started.elapsed().as_millis(), state(id.clone(), None).await?);
                current = id;
            }
            Err(e) => println!("MoveFolder в собственную подпапку: отказ {} за {} мс (ожидаемо)", transport_error_code(&e), started.elapsed().as_millis()),
        }

        let started = std::time::Instant::now();
        match t.delete_folder(&current, false).await {
            Ok(()) => println!("DeleteFolder MoveToDeletedItems: Ok за {} мс; {}", started.elapsed().as_millis(), state(current.clone(), Some(sub.clone())).await?),
            Err(e) => println!("DeleteFolder MoveToDeletedItems: отказ {}", transport_error_code(&e)),
        }
        let started = std::time::Instant::now();
        match t.move_folder(&current, &root).await {
            Ok(id) => {
                println!("MoveFolder из «Удалённых» в корень: Ok за {} мс; {}; {}", started.elapsed().as_millis(), same(&id, &current), state(id.clone(), Some(sub.clone())).await?);
                current = id;
            }
            Err(e) => println!("MoveFolder из «Удалённых» в корень: отказ {}", transport_error_code(&e)),
        }
        Ok::<(FolderId, FolderId), anyhow::Error>((current, once_now))
    }
    .await;
    let (current, once_now) = match &outcome {
        Ok(v) => v.clone(),
        Err(_) => (FolderId { id: folder.id.clone(), change_key: None }, FolderId { id: once.id.clone(), change_key: None }),
    };
    // Удаление по одной с синхронизацией иерархии после каждой: сообщает ли сервер `Delete`.
    for (what, id) in [("без переноса", &control), ("перенесённая в соседнюю", &once_now), ("побывавшая в «Удалённых»", &current), ("цель", &target)] {
        match t.delete_folder(id, true).await {
            Ok(()) => {
                let reported = match refresh_hierarchy(t, store, account).await {
                    Ok(c) => format!("изменений {}, Delete этой папки {}", c.len(), if c.iter().any(|x| matches!(x, FolderChange::Delete(f) if f.id == id.id)) { "есть" } else { "НЕТ" }),
                    Err(e) => format!("{e}"),
                };
                println!("DeleteFolder HardDelete ({what}): Ok; SyncFolderHierarchy: {reported}");
            }
            Err(e) => println!("DeleteFolder HardDelete ({what}): {e} — папка осталась в ящике!"),
        }
    }
    outcome.map(|_| ())
}

/// Поля персоны, которые проверяет `contact-check` правкой по одному: имя `FieldURI`, ключ массива в
/// ответе персоны и тестовое значение (печатается только факт, не значение).
const PERSONA_PROBE_UPDATES: &[(&str, &str, &str)] = &[
    ("PersonaHomePhones", "HomePhonesArray", "+7 000 000-00-03"),
    ("PersonaDepartments", "DepartmentsArray", "Отдел"),
    ("PersonaOfficeLocations", "OfficeLocationsArray", "Офис"),
];

/// Проба записи личного контакта (`aiowa contact-check --yes-i-know`, § 5r): `CreatePersona`
/// «[AIOWA] Тест …» в папке «Контакты» полями из HAR браузерной OWA, правка полей по одному
/// (`UpdatePersona`), перечитывание `GetItem` после записи, связка `ItemId` → `PersonaId` через
/// `FindPeople` по папке и удаление `DeletePersonas`. Печатаются коды, длительности, имена полей и
/// флаги «записалось», без значений.
async fn contact_check(t: &OwaTransport, store: &Store, account: AccountId) -> Result<()> {
    use aiowa_transport_owa::protocol::{self, persona_update as upd, PERSONA_PERSON};
    let (_, folder_server_id) = store.folder_by_distinguished(account, "contacts")?.ok_or_else(|| anyhow!("папки «Контакты» нет в локальной базе: сначала синхронизация"))?;
    let deleted_server_id = store.folder_by_distinguished(account, "deleteditems")?.map(|(_, id)| id);
    let folder = FolderId { id: folder_server_id, change_key: None };
    let arrays = |v: &serde_json::Value| -> Vec<String> { v.as_object().map(|o| o.keys().filter(|k| k.ends_with("Array") || *k == "Notes").cloned().collect()).unwrap_or_default() };
    let stamp = jiff::Zoned::now().strftime("%H:%M:%S").to_string();
    let name = format!("[AIOWA] Тест {stamp}");
    let email = "aiowa-test@example.invalid";
    let phone = "+7 000 000-00-01";
    let started = std::time::Instant::now();
    let created = t
        .persona_call(
            "CreatePersona",
            protocol::create_persona_body(
                &folder,
                PERSONA_PERSON,
                vec![
                    upd("PersonaGivenNames", Some(""), Some(&name)),
                    upd("PersonaEmails1", None, Some(email)),
                    upd("PersonaEmails1OriginalDisplayNames", None, Some(email)),
                    upd("PersonaEmails1DisplayNames", None, None),
                    upd("PersonaBusinessPhoneNumbers", Some(""), Some(phone)),
                    // Поля сверх HAR — сразу при создании.
                    upd("PersonaSurnames", Some(""), Some("Проверка")),
                    upd("PersonaMobilePhones", Some(""), Some("+7 000 000-00-02")),
                    upd("PersonaCompanyNames", Some(""), Some("[AIOWA] Компания")),
                    upd("PersonaTitles", Some(""), Some("Тест")),
                ],
            ),
        )
        .await
        .map_err(|e| anyhow!("CreatePersona: {}", transport_error_code(&e)))?;
    let Some((persona_id, item_id)) = protocol::parse_persona_written(&created) else {
        bail!("CreatePersona: в ответе нет PersonaId (ключи: {})", created.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default());
    };
    println!("CreatePersona: {} мс, PersonaId {} символов, контакт {}, массивы ответа: {}", started.elapsed().as_millis(), persona_id.len(), item_id.as_ref().map(|i| format!("{} символов", i.id.len())).unwrap_or_else(|| "не найден".into()), arrays(&created).join(", "));
    let outcome = async {
        let item_id = item_id.ok_or_else(|| anyhow!("в ответе нет идентификатора контакта"))?;
        let reread = |label: &'static str| {
            let id = item_id.clone();
            async move {
                match t.get_contact_items(std::slice::from_ref(&id)).await {
                    Ok(v) => match v.into_iter().next().flatten() {
                        Some(c) => println!(
                            "  GetItem ({label}): имя {}, фамилия {}, компания {}, должность {}, отдел {}, офис {}, адресов {}, телефонов {} [{}], заметки {}",
                            c.given_name.is_some(), c.surname.is_some(), c.company.is_some(), c.job_title.is_some(), c.department.is_some(), c.office.is_some(),
                            c.emails.len(), c.phones.len(), c.phones.iter().map(|p| p.key.clone().unwrap_or_else(|| "?".into())).collect::<Vec<_>>().join(","), c.notes.as_deref().is_some_and(|n| !n.trim().is_empty())
                        ),
                        None => println!("  GetItem ({label}): контакта нет"),
                    },
                    Err(e) => println!("  GetItem ({label}): отказ {}", transport_error_code(&e)),
                }
            }
        };
        reread("после создания").await;
        // Связка ItemId → PersonaId, как для контакта, созданного не в AIOWA.
        match t.call("FindPeople", protocol::V_2017, protocol::find_folder_personas_body(&folder, 0, 200)).await {
            Ok(v) => {
                let people = protocol::find_people_array(&v).cloned().unwrap_or_default();
                let found = people.iter().find(|p| p.get("AttributionsArray").and_then(serde_json::Value::as_array).is_some_and(|a| a.iter().any(|x| x.pointer("/SourceId/Id").and_then(serde_json::Value::as_str) == Some(item_id.id.as_str()))));
                println!("FindPeople по папке: персон {}, контакт найден по атрибуции {}, PersonaId совпал {}", people.len(), found.is_some(), found.and_then(|p| p.pointer("/PersonaId/Id")).and_then(serde_json::Value::as_str) == Some(persona_id.as_str()));
            }
            Err(e) => println!("FindPeople по папке: отказ {}", transport_error_code(&e)),
        }
        // Поля по одному: принято ли и появилось ли в ответе.
        for (field, key, value) in PERSONA_PROBE_UPDATES {
            let started = std::time::Instant::now();
            match t.persona_call("UpdatePersona", protocol::update_persona_body(&persona_id, PERSONA_PERSON, vec![upd(field, Some(""), Some(value))])).await {
                Ok(v) => println!("UpdatePersona {field}: {} мс, в ответе {key}: {}", started.elapsed().as_millis(), v.get(*key).is_some_and(|x| !x.is_null())),
                Err(e) => println!("UpdatePersona {field}: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis()),
            }
        }
        // Правка заполненного поля: прежнее значение — как у OWA.
        let started = std::time::Instant::now();
        match t.persona_call("UpdatePersona", protocol::update_persona_body(&persona_id, PERSONA_PERSON, vec![upd("PersonaBusinessPhoneNumbers", Some(phone), Some("+7 000 000-00-09"))])).await {
            Ok(v) => println!(
                "UpdatePersona рабочий телефон (замена): {} мс, номеров в ответе {}",
                started.elapsed().as_millis(),
                v.get("BusinessPhoneNumbersArray").and_then(serde_json::Value::as_array).map(Vec::len).unwrap_or(0)
            ),
            Err(e) => println!("UpdatePersona рабочий телефон (замена): отказ {}", transport_error_code(&e)),
        }
        // Очистка поля: пустое новое значение.
        match t.persona_call("UpdatePersona", protocol::update_persona_body(&persona_id, PERSONA_PERSON, vec![upd("PersonaMobilePhones", Some("+7 000 000-00-02"), Some(""))])).await {
            Ok(v) => println!("UpdatePersona очистка мобильного: в ответе MobilePhonesArray {}", v.get("MobilePhonesArray").is_some_and(|x| !x.is_null())),
            Err(e) => println!("UpdatePersona очистка мобильного: отказ {}", transport_error_code(&e)),
        }
        // Смена имени и адреса: в HAR их не было.
        let new_name = format!("{name} 2");
        let new_email = "aiowa-test-2@example.invalid";
        let started = std::time::Instant::now();
        match t
            .persona_call(
                "UpdatePersona",
                protocol::update_persona_body(
                    &persona_id,
                    PERSONA_PERSON,
                    vec![upd("PersonaGivenNames", Some(&name), Some(&new_name)), upd("PersonaEmails1", Some(email), Some(new_email)), upd("PersonaEmails1OriginalDisplayNames", Some(email), Some(new_email))],
                ),
            )
            .await
        {
            Ok(_) => println!("UpdatePersona имя и адрес: {} мс", started.elapsed().as_millis()),
            Err(e) => println!("UpdatePersona имя и адрес: отказ {}", transport_error_code(&e)),
        }
        match t.get_contact_items(std::slice::from_ref(&item_id)).await {
            Ok(v) => match v.into_iter().next().flatten() {
                Some(c) => println!(
                    "  GetItem (после смены имени и адреса): имя новое {}, адресов {}, адрес новый {}, старый остался {}",
                    c.given_name.as_deref() == Some(new_name.as_str()),
                    c.emails.len(),
                    c.emails.iter().any(|e| e.email.eq_ignore_ascii_case(new_email)),
                    c.emails.iter().any(|e| e.email.eq_ignore_ascii_case(email))
                ),
                None => println!("  GetItem (после смены имени и адреса): контакта нет"),
            },
            Err(e) => println!("  GetItem (после смены имени и адреса): отказ {}", transport_error_code(&e)),
        }
        reread("после правок").await;
        Ok::<ItemId, anyhow::Error>(item_id)
    }
    .await;
    // Удаление — всегда, даже если проверки выше упали.
    let started = std::time::Instant::now();
    match t.delete_personas(std::slice::from_ref(&persona_id)).await {
        Ok(v) => println!("DeletePersonas: {} мс, ответ {}", started.elapsed().as_millis(), protocol::json_shape(&v, 1)),
        Err(e) => println!("DeletePersonas: отказ {} — тестовый контакт «{name}» удалить вручную", transport_error_code(&e)),
    }
    if let Ok(item_id) = &outcome {
        match t.call("GetItem", protocol::V_2017, protocol::get_contact_items_body(std::slice::from_ref(item_id))).await {
            Ok(v) => {
                let msgs = protocol::response_messages(&v);
                let m = msgs.first().map(|m| (*m).clone()).unwrap_or_default();
                match protocol::message_error(&m) {
                    Some((code, _)) => println!("После удаления GetItem: {code}"),
                    None => {
                        let parent = m.pointer("/Items/0/ParentFolderId/Id").and_then(serde_json::Value::as_str);
                        println!("После удаления контакт на сервере есть, в «Удалённых»: {}", parent.is_some() && parent == deleted_server_id.as_deref());
                    }
                }
            }
            Err(e) => println!("После удаления GetItem: отказ {}", transport_error_code(&e)),
        }
    }
    outcome.map(|_| ())
}

/// Проба контактов Skype (`aiowa skype-contacts`): папки `folders` (из локальной базы) целиком
/// через `sync_contact_items` без состояния, затем счётчики по разобранным элементам. Значения —
/// имена, адреса, телефоны — не печатаются; повторы считаются по адресу и SIP в нижнем регистре.
async fn skype_contacts_probe(t: &OwaTransport, folders: &[SyncFolder]) -> Result<()> {
    use std::collections::{BTreeMap, HashMap};
    for f in folders {
        let folder = FolderRef::Id(FolderId { id: f.server_id.clone(), change_key: None });
        let started = std::time::Instant::now();
        let mut state: Option<SyncState> = None;
        let mut items: Vec<aiowa_core::ContactItem> = Vec::new();
        let (mut pages, mut deletes) = (0usize, 0usize);
        loop {
            let ch = t.sync_contact_items(&folder, state.as_ref(), 100).await.map_err(|e| anyhow!("SyncFolderItems «{}»: {e}", f.distinguished.as_deref().unwrap_or("?")))?;
            pages += 1;
            for c in ch.changes {
                match c {
                    aiowa_core::ContactChange::Create(c) | aiowa_core::ContactChange::Update(c) => items.push(c),
                    aiowa_core::ContactChange::Delete(_) => deletes += 1,
                }
            }
            state = Some(ch.state);
            if ch.includes_last || pages >= 20 {
                break;
            }
        }
        println!("папка {} (на сервере {}): элементов {}, удалений {deletes}, страниц {pages}, {} мс", f.distinguished.as_deref().unwrap_or("?"), f.total_count, items.len(), started.elapsed().as_millis());
        let mut classes: BTreeMap<String, usize> = BTreeMap::new();
        let mut fields: BTreeMap<&str, usize> = BTreeMap::new();
        let mut email_keys: HashMap<String, usize> = HashMap::new();
        let mut sip_keys: HashMap<String, usize> = HashMap::new();
        let mut name_keys: HashMap<String, usize> = HashMap::new();
        let (mut no_email, mut no_email_no_sip, mut groups, mut members) = (0usize, 0usize, 0usize, 0usize);
        for c in &items {
            *classes.entry(c.item_class.clone().unwrap_or_else(|| "—".into())).or_default() += 1;
            for (k, v) in [
                ("display_name", c.display_name.is_some()),
                ("file_as", c.file_as.is_some()),
                ("given/surname", c.given_name.is_some() || c.surname.is_some()),
                ("company", c.company.is_some()),
                ("job_title", c.job_title.is_some()),
                ("department", c.department.is_some()),
                ("office", c.office.is_some()),
                ("emails", !c.emails.is_empty()),
                ("phones", !c.phones.is_empty()),
                ("im_addresses", !c.im_addresses.is_empty()),
                ("notes", c.notes.is_some()),
                ("has_photo", c.has_photo),
            ] {
                if v {
                    *fields.entry(k).or_default() += 1;
                }
            }
            if c.is_group() {
                groups += 1;
                members += c.members.len();
            }
            match c.primary_email() {
                Some(e) => *email_keys.entry(e).or_default() += 1,
                None => no_email += 1,
            }
            let sip = c.im_addresses.iter().map(|s| s.trim().to_lowercase()).find(|s| !s.is_empty());
            if c.primary_email().is_none() && sip.is_none() {
                no_email_no_sip += 1;
            }
            if let Some(s) = sip {
                *sip_keys.entry(s).or_default() += 1;
            }
            if let Some(n) = c.list_name() {
                *name_keys.entry(n.to_lowercase()).or_default() += 1;
            }
        }
        let dups = |m: &HashMap<String, usize>| (m.len(), m.values().filter(|n| **n > 1).count(), m.values().copied().max().unwrap_or(0));
        println!("  классы: {classes:?}");
        println!("  поля (у скольких есть): {fields:?}");
        let (u, d, mx) = dups(&email_keys);
        println!("  адрес: без адреса {no_email}, разных адресов {u}, повторяется {d} (до {mx} раз)");
        let (u, d, mx) = dups(&sip_keys);
        println!("  SIP: разных {u}, повторяется {d} (до {mx} раз); без адреса и без SIP {no_email_no_sip}");
        let (u, d, mx) = dups(&name_keys);
        println!("  имя: разных {u}, повторяется {d} (до {mx} раз); групп {groups}, участников в них {members}");
        let notes: Vec<&str> = items.iter().filter_map(|c| c.notes.as_deref()).collect();
        let distinct_notes: std::collections::HashSet<&str> = notes.iter().copied().collect();
        let lens: Vec<usize> = notes.iter().map(|n| n.chars().count()).collect();
        println!(
            "  заметки: {} (разных {}), длина {}–{}, html {}, со «sip:» {}, с «http» {}, многострочных {}",
            notes.len(),
            distinct_notes.len(),
            lens.iter().min().unwrap_or(&0),
            lens.iter().max().unwrap_or(&0),
            items.iter().filter(|c| c.notes_is_html).count(),
            notes.iter().filter(|n| n.to_lowercase().contains("sip:")).count(),
            notes.iter().filter(|n| n.to_lowercase().contains("http")).count(),
            notes.iter().filter(|n| n.contains('\n')).count()
        );
        let mut keys: BTreeMap<String, usize> = BTreeMap::new();
        for c in &items {
            for e in &c.emails {
                *keys.entry(format!("email:{}:{}", e.key.as_deref().unwrap_or("-"), e.email.contains('@'))).or_default() += 1;
            }
            for ph in &c.phones {
                *keys.entry(format!("phone:{}", ph.key.as_deref().unwrap_or("-"))).or_default() += 1;
            }
            for im in &c.im_addresses {
                *keys.entry(format!("im:sip={}", im.to_lowercase().starts_with("sip:"))).or_default() += 1;
            }
            for ad in &c.addresses {
                *keys.entry(format!("addr:{}", ad.key.as_deref().unwrap_or("-"))).or_default() += 1;
            }
        }
        println!("  ключи словарей: {keys:?}");
        // Повторы по SIP: одинаковы ли они по составу полей, и совпадает ли SIP с адресом.
        let mut by_sip: HashMap<String, Vec<&aiowa_core::ContactItem>> = HashMap::new();
        for c in &items {
            if let Some(s) = c.im_addresses.iter().map(|s| s.trim().to_lowercase()).find(|s| !s.is_empty()) {
                by_sip.entry(s).or_default().push(c);
            }
        }
        let (mut same, mut differ, mut sip_eq_mail) = (0usize, 0usize, 0usize);
        for (sip, group) in &by_sip {
            let shape = |c: &aiowa_core::ContactItem| (c.primary_email(), c.company.clone(), c.job_title.clone(), c.phones.len(), c.notes.is_some(), c.list_name());
            if group.len() > 1 {
                if group.iter().all(|c| shape(c) == shape(group[0])) { same += 1 } else { differ += 1 }
            }
            if group.iter().any(|c| c.primary_email().is_some_and(|m| sip.trim_start_matches("sip:") == m)) {
                sip_eq_mail += 1;
            }
        }
        println!("  повторы по SIP: одинаковых {same}, различаются {differ}; SIP = адресу у {sip_eq_mail} из {}", by_sip.len());
        // Форма адреса Skype (домен и имя — как у почты ли), без значений.
        let mut im_shape: BTreeMap<String, usize> = BTreeMap::new();
        for c in &items {
            for im in &c.im_addresses {
                let l = im.trim().to_lowercase();
                let dom = l.rsplit_once('@').map(|(_, d)| d.to_string());
                let same_dom = c.primary_email().zip(dom.clone()).is_some_and(|(m, d)| m.ends_with(&format!("@{d}")));
                let local_eq = c.primary_email().is_some_and(|m| m.split('@').next() == l.split('@').next());
                *im_shape.entry(format!("@{} домен-как-почта {same_dom} имя-как-почта {local_eq} пробелы {}", dom.is_some(), l.contains(' '))).or_default() += 1;
            }
        }
        println!("  форма SIP: {im_shape:?}");
        let mut diff_fields: BTreeMap<&str, usize> = BTreeMap::new();
        for group in by_sip.values().filter(|g| g.len() > 1) {
            let a = group[0];
            for b in &group[1..] {
                for (k, d) in [
                    ("email", a.primary_email() != b.primary_email()),
                    ("company", a.company != b.company),
                    ("job_title", a.job_title != b.job_title),
                    ("phones", a.phones != b.phones),
                    ("notes", a.notes != b.notes),
                    ("list_name", a.list_name() != b.list_name()),
                    ("display_name", a.display_name != b.display_name),
                    ("modified_at", a.modified_at != b.modified_at),
                ] {
                    if d {
                        *diff_fields.entry(k).or_default() += 1;
                    }
                }
            }
        }
        println!("  чем различаются повторы: {diff_fields:?}");
        // Что теряет показ одной, самой свежей копии: у скольких людей поле есть хоть в одной копии
        // и сколько из них — в самой свежей.
        let mut kept: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        for group in by_sip.values() {
            let newest = group.iter().max_by_key(|c| c.modified_at).copied().unwrap_or(group[0]);
            for (k, has) in [
                ("phones", (|c: &aiowa_core::ContactItem| !c.phones.is_empty()) as fn(&aiowa_core::ContactItem) -> bool),
                ("email", |c| c.primary_email().is_some()),
                ("company", |c| c.company.is_some()),
                ("job_title", |c| c.job_title.is_some()),
                ("office", |c| c.office.is_some()),
                ("addresses", |c| !c.addresses.is_empty()),
            ] {
                let e = kept.entry(k).or_default();
                if group.iter().any(|c| has(c)) {
                    e.0 += 1;
                    if has(newest) {
                        e.1 += 1;
                    }
                }
            }
        }
        println!("  людей с полем (в любой копии, в самой свежей): {kept:?}");
    }
    Ok(())
}

/// Проба статусов без входа в IM (`aiowa presence`, этап 8 плана docs/patch2-people.md): SIP-адреса
/// коллег из `FindPeople` (`ImAddress`), подписка `InstantMessageNotification`, `GetPresence` и поток
/// уведомлений `seconds` секунд. `InstantMessageSignIn` не вызывается. Печатаются только число
/// адресов, виды блоков и значения статусов — не адреса и не имена.
async fn presence_probe(t: &OwaTransport, query: &str, max: usize, seconds: u64) -> Result<()> {
    use aiowa_transport_owa::protocol;
    let v = t.call("FindPeople", protocol::V_2017, protocol::find_people_body(query, 25)).await.map_err(|e| anyhow!("FindPeople: {e}"))?;
    let mut uris: Vec<String> = Vec::new();
    for p in protocol::find_people_array(&v).map(Vec::as_slice).unwrap_or_default() {
        let im = protocol::first_text(p, &["ImAddress"]).unwrap_or_default();
        if im.to_ascii_lowercase().starts_with("sip:") && !uris.contains(&im) {
            uris.push(im);
        }
        if uris.len() >= max {
            break;
        }
    }
    println!("FindPeople: SIP-адресов у найденных {} (запрос {} символов)", uris.len(), query.chars().count());
    if uris.is_empty() {
        bail!("у найденных записей нет SIP-адреса (ImAddress) — проверять нечего");
    }
    let subs = vec![SubscriptionRequest { id: new_guid(), kind: NotificationKind::InstantMessage }];
    subscribe_and_report(t, &subs, &Default::default()).await?;
    let cid = new_guid();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NotificationEvent>();
    let sink = move |ev: NotificationEvent| {
        let _ = tx.send(ev);
    };
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let ask_at = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let (mut asked, mut signed_in) = (false, false);
    let mut values: std::collections::BTreeMap<String, usize> = Default::default();
    let mut payloads: std::collections::BTreeMap<String, usize> = Default::default();
    let mut answered = 0usize;
    'outer: loop {
        {
            let stream = t.notification_stream(&cid, &sink);
            tokio::pin!(stream);
            loop {
                tokio::select! {
                    r = &mut stream => {
                        if let Err(e) = r {
                            println!("[{:>5.1} с] поток прерван: {e}", started.elapsed().as_secs_f32());
                            break 'outer;
                        }
                        break;
                    }
                    Some(ev) = rx.recv() => {
                        if let NotificationEvent::InstantMessage { payload_type, presences, own_presence } = &ev {
                            *payloads.entry(payload_type.clone()).or_default() += 1;
                            for p in presences {
                                *values.entry(p.presence.clone()).or_default() += 1;
                            }
                            answered += presences.iter().filter(|p| uris.iter().any(|u| u.eq_ignore_ascii_case(&p.sip_uri))).count();
                            if payload_type == "SignOn" || own_presence.is_some() {
                                signed_in = true;
                            }
                            println!("[{:>5.1} с] InstantMessage {payload_type}: статусов {}{}", started.elapsed().as_secs_f32(), presences.len(), own_presence.as_ref().map(|o| format!(", свой статус {o}")).unwrap_or_default());
                        } else if !matches!(ev, NotificationEvent::KeepAlive) {
                            println!("[{:>5.1} с] {}", started.elapsed().as_secs_f32(), ev.kind_name());
                        }
                    }
                    _ = tokio::time::sleep_until(ask_at), if !asked => {
                        asked = true;
                        let t0 = std::time::Instant::now();
                        match t.get_presence(&uris).await {
                            Ok(v) => println!("[{:>5.1} с] GetPresence ({} адресов): {} мс, ответ {}", started.elapsed().as_secs_f32(), uris.len(), t0.elapsed().as_millis(), protocol::json_shape(&v, 2)),
                            Err(e) => println!("[{:>5.1} с] GetPresence: отказ {} за {} мс", started.elapsed().as_secs_f32(), transport_error_code(&e), t0.elapsed().as_millis()),
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => break 'outer,
                }
            }
        }
        if let Err(e) = t.finish_notification_stream(&cid).await {
            println!("FinishNotificationRequest: {e}");
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    if let Err(e) = t.finish_notification_stream(&cid).await {
        println!("FinishNotificationRequest: {e}");
    }
    println!("Итог: блоков IM по видам {payloads:?}; статусы {values:?}; ответов по спрошенным адресам {answered} из {}", uris.len());
    if signed_in {
        println!("ВНИМАНИЕ: в потоке был вход в IM (SignOn или свой статус) — сервер вошёл в IM сам");
    } else if answered == 0 {
        println!("Без входа в IM статусов не пришло");
    }
    Ok(())
}

/// Подписки для `notify`: строки каждой папки и, если не `rows_only`, остальные типы.
fn notify_subscriptions(folders: &[(FolderId, String)], calendar: Option<&FolderId>, rows_only: bool) -> Vec<SubscriptionRequest> {
    let mut subs: Vec<SubscriptionRequest> = folders.iter().map(|(f, _)| SubscriptionRequest { id: new_guid(), kind: NotificationKind::FolderRows { folder: f.clone() } }).collect();
    if !rows_only {
        subs.push(SubscriptionRequest { id: new_guid(), kind: NotificationKind::NewMail });
        subs.push(SubscriptionRequest { id: new_guid(), kind: NotificationKind::Hierarchy });
        subs.push(SubscriptionRequest { id: new_guid(), kind: NotificationKind::Unseen });
        if let Some(c) = calendar {
            subs.push(SubscriptionRequest { id: new_guid(), kind: NotificationKind::Calendar { folder: c.clone() } });
        }
    }
    subs
}

/// Подписаться и напечатать итог по каждой подписке.
async fn subscribe_and_report(t: &aiowa_transport_owa::OwaTransport, subs: &[SubscriptionRequest], folder_names: &std::collections::HashMap<String, String>) -> Result<usize> {
    let started = std::time::Instant::now();
    let results = t.subscribe_notifications(subs).await.map_err(|e| anyhow!("SubscribeToNotification: {e}"))?;
    let created = results.iter().filter(|r| r.created).count();
    println!("SubscribeToNotification: {} из {} за {} мс", created, subs.len(), started.elapsed().as_millis());
    for (s, r) in subs.iter().zip(&results) {
        let target = match &s.kind {
            NotificationKind::FolderRows { folder } | NotificationKind::Calendar { folder } => format!(" ({})", folder_names.get(&folder.id).cloned().unwrap_or_else(|| "календарь".into())),
            _ => String::new(),
        };
        println!("  {}{}: {}", s.kind.name(), target, if r.created { "создана".to_string() } else { format!("отказ: {}", r.error.as_deref().unwrap_or("?")) });
    }
    Ok(created)
}

/// Местная полночь даты `YYYY-MM-DD` как момент UTC (границы окон календаря).
fn local_midnight(date: &str) -> Result<jiff::Timestamp> {
    let d: jiff::civil::Date = date.trim().parse().with_context(|| format!("дата «{date}» не в формате YYYY-MM-DD"))?;
    Ok(d.to_zoned(jiff::tz::TimeZone::system()).map_err(|e| anyhow!("дата «{date}»: {e}"))?.timestamp())
}

/// Граница события «весь день» для транспорта: полночь UTC даты `YYYY-MM-DD` — так дата кодируется
/// моментом, а транспорт шлёт её местной полуночью пояса пользователя (§ 5i документации протокола).
fn all_day_bound(date: &str) -> Result<jiff::Timestamp> {
    let d: jiff::civil::Date = date.trim().parse().with_context(|| format!("дата «{date}» не в формате YYYY-MM-DD"))?;
    all_day_bound_date(d)
}

fn all_day_bound_date(d: jiff::civil::Date) -> Result<jiff::Timestamp> {
    Ok(d.to_zoned(jiff::tz::TimeZone::UTC).map_err(|e| anyhow!("дата «{d}»: {e}"))?.timestamp())
}

/// Пояс пользователя для записи в календарь: из кэша базы (`Store::owa_time_zone`, ключ
/// `OWA_TIME_ZONE_KEY` в `sync_state`); когда записи нет или она старше суток
/// (`OWA_TIME_ZONE_TTL_MS`) — из настроек OWA (`GetUserConfiguration`) с записью в кэш («в OWA
/// пояс не задан» тоже кэшируется). Если сервер не ответил, а устаревший пояс в кэше есть,
/// остаётся он.
async fn calendar_time_zone(t: &OwaTransport, store: &Store, account: AccountId) -> Result<Option<String>> {
    let cached = store.owa_time_zone(account)?;
    if let Some(c) = &cached
        && !c.stale
    {
        match &c.zone {
            Some(tz) => println!("Пояс пользователя (кэш базы): {tz}"),
            None => println!("Пояс пользователя (кэш базы): в OWA не задан, запись в календарь пойдёт в контексте UTC"),
        }
        return Ok(c.zone.clone());
    }
    let refreshed = cached.is_some();
    let started = std::time::Instant::now();
    let tz = match t.user_time_zone().await {
        Ok(tz) => tz,
        Err(e) => {
            if let Some(tz) = cached.and_then(|c| c.zone) {
                println!("GetUserConfiguration OWA.UserOptions: {e}; остаётся пояс из кэша базы (старше суток): {tz}");
                return Ok(Some(tz));
            }
            return Err(anyhow!("GetUserConfiguration OWA.UserOptions: {e}"));
        }
    };
    store.set_owa_time_zone(account, tz.as_deref())?;
    let saved = if refreshed { "кэш обновлён" } else { "записан в кэш" };
    match &tz {
        Some(z) => println!("Пояс пользователя (OWA.UserOptions за {} мс, {saved}): {z}", started.elapsed().as_millis()),
        None => println!("Пояс пользователя в OWA.UserOptions не задан ({} мс, {saved}): запись в календарь пойдёт в контексте UTC", started.elapsed().as_millis()),
    }
    Ok(tz)
}

fn fmt_local(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%d.%m %a %H:%M").to_string()).unwrap_or_else(|_| ms.to_string())
}

/// Проверка «конец позже начала» после правки (`calendar-update`) и строка «начало – конец» для
/// плана. У события на весь день границы сравниваются по календарным датам
/// (`all_day_civil_date`, конец исключая), потому что они в разных кодировках: новые из
/// `--start/--end` — полуночи UTC дат (`all_day_bound`), а недостающая берётся из кэша, где
/// лежат местные полуночи пояса пользователя с сервера (`…T21:00:00Z`, § 5i); сравнение по
/// миллисекундам пропустило бы `--end` той же даты. У обычного события — по моментам.
fn updated_span(is_all_day: bool, start_ms: i64, end_ms: i64) -> Result<String> {
    if is_all_day {
        let day = |ms: i64| Ok::<_, anyhow::Error>(aiowa_core::all_day_civil_date(jiff::Timestamp::from_millisecond(ms)?));
        let (start, end) = (day(start_ms)?, day(end_ms)?);
        if end <= start {
            bail!("последний день события должен быть позже первого ({start} – {end}, конец исключая)");
        }
        Ok(format!("{start} – {end} (весь день, конец исключая)"))
    } else {
        if end_ms <= start_ms {
            bail!("конец должен быть позже начала ({} – {})", fmt_local(start_ms), fmt_local(end_ms));
        }
        Ok(format!("{} – {}", fmt_local(start_ms), fmt_local(end_ms)))
    }
}

/// Сводка окна календаря из кэша: только счётчики и флаги, без тем, мест и имён.
fn print_calendar_rows(rows: &[aiowa_store::CalendarRow]) {
    let count = |f: &dyn Fn(&aiowa_store::CalendarRow) -> bool| rows.iter().filter(|r| f(r)).count();
    println!(
        "Событий {}: весь день {}, повторяющихся {} (экземпляров {}, исключений {}), встреч {}, отменённых {}, с вложениями {}, с местом {}, с подробностями {}",
        rows.len(),
        count(&|r| r.is_all_day),
        count(&|r| CalendarItemType::parse(&r.calendar_type).is_recurring()),
        count(&|r| r.calendar_type == "Occurrence"),
        count(&|r| r.calendar_type == "Exception"),
        count(&|r| r.is_meeting),
        count(&|r| r.is_cancelled),
        count(&|r| r.has_attachments),
        count(&|r| r.location.is_some()),
        count(&|r| r.has_details),
    );
    let mut by_busy: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut by_response: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut by_sensitivity: std::collections::BTreeMap<&str, usize> = Default::default();
    for r in rows {
        *by_busy.entry(&r.free_busy).or_default() += 1;
        *by_response.entry(&r.my_response).or_default() += 1;
        *by_sensitivity.entry(r.sensitivity.as_deref().unwrap_or("(нет)")).or_default() += 1;
    }
    println!("Занятость: {by_busy:?}; мой ответ: {by_response:?}; конфиденциальность: {by_sensitivity:?}");
    println!("{:>3}  {:<16} {:<16} {:>5} {:<15} {:<16} {:<18} {:>6} {:>6} {:>4} {:>5} {:>5}", "#", "Начало (местн.)", "Конец", "Длит", "Тип", "Занятость", "Мой ответ", "Встр.", "Отмен", "Влож", "Тема", "Орг.");
    for (i, r) in rows.iter().enumerate() {
        let minutes = (r.end_at - r.start_at) / 60_000;
        let duration = if r.is_all_day { "день".to_string() } else if minutes % 60 == 0 { format!("{}ч", minutes / 60) } else { format!("{minutes}м") };
        println!(
            "{:>3}  {:<16} {:<16} {:>5} {:<15} {:<16} {:<18} {:>6} {:>6} {:>4} {:>5} {:>5}",
            i + 1,
            fmt_local(r.start_at),
            fmt_local(r.end_at),
            duration,
            r.calendar_type,
            r.free_busy,
            r.my_response,
            if r.is_meeting { "да" } else { "" },
            if r.is_cancelled { "да" } else { "" },
            if r.has_attachments { "да" } else { "" },
            r.subject.as_ref().map(|s| s.chars().count()).unwrap_or(0),
            if r.organizer_email.is_some() { "есть" } else { "" },
        );
    }
}

/// Местное время `YYYY-MM-DDTHH:MM[:SS]` (или с пробелом вместо `T`) как момент UTC.
fn local_datetime(s: &str) -> Result<jiff::Timestamp> {
    let mut text = s.trim().replacen(' ', "T", 1);
    if text.len() == "2026-10-25T09:00".len() {
        text.push_str(":00");
    }
    let dt: jiff::civil::DateTime = text.parse().with_context(|| format!("время «{s}» не в формате YYYY-MM-DDTHH:MM"))?;
    Ok(dt.to_zoned(jiff::tz::TimeZone::system()).map_err(|e| anyhow!("время «{s}»: {e}"))?.timestamp())
}

/// Местные сутки, содержащие момент: `[полночь, следующая полночь)` как моменты UTC.
fn local_day_window(t: jiff::Timestamp) -> Result<(jiff::Timestamp, jiff::Timestamp)> {
    let tz = jiff::tz::TimeZone::system();
    let date = t.to_zoned(tz.clone()).date();
    let start = date.to_zoned(tz.clone()).map_err(|e| anyhow!("{e}"))?.timestamp();
    let end = date.tomorrow().map_err(|e| anyhow!("{e}"))?.to_zoned(tz).map_err(|e| anyhow!("{e}"))?.timestamp();
    Ok((start, end))
}

/// Занятость из ключа интерфейса; неизвестный ключ — ошибка (а не `NoData`).
fn parse_free_busy(s: &str) -> Result<FreeBusy> {
    let fb = FreeBusy::parse(s);
    if fb == FreeBusy::NoData && !s.eq_ignore_ascii_case("no_data") && !s.eq_ignore_ascii_case("nodata") {
        bail!("занятость «{s}»: ожидается free, tentative, busy, oof или working_elsewhere");
    }
    Ok(fb)
}

/// Адреса участников из флагов с проверкой формы.
fn attendee_participants(values: &[String], what: &str) -> Result<Vec<Participant>> {
    let addresses = split_addresses(values);
    if let Some(bad) = addresses.iter().find(|a| !looks_like_email(a)) {
        bail!("{what}: адрес «{bad}» не похож на почтовый");
    }
    Ok(participants(&addresses))
}

/// Длительность события для печати: «день», «1ч», «45м».
fn fmt_duration(r: &CalendarRow) -> String {
    let minutes = (r.end_at - r.start_at) / 60_000;
    if r.is_all_day {
        "день".to_string()
    } else if minutes % 60 == 0 {
        format!("{}ч", minutes / 60)
    } else {
        format!("{minutes}м")
    }
}

/// Строка кэша календаря одной строкой без темы, места и имён: времена, флаги, длины, напоминание.
fn describe_calendar_row(store: &Store, r: &CalendarRow) -> Result<String> {
    let reminder = store.calendar_reminder_minutes(r.calendar_pk)?;
    Ok(format!(
        "calendar_pk {}: {} – {} ({}), весь день {}, тип {}, занятость {}, мой ответ {}, встреча {}, отменено {}, конфиденциальность {}, тема {} символов, место {}, напоминание {}, ChangeKey {}",
        r.calendar_pk,
        fmt_local(r.start_at),
        fmt_local(r.end_at),
        fmt_duration(r),
        if r.is_all_day { "да" } else { "нет" },
        r.calendar_type,
        r.free_busy,
        r.my_response,
        if r.is_meeting { "да" } else { "нет" },
        if r.is_cancelled { "да" } else { "нет" },
        r.sensitivity.as_deref().unwrap_or("(нет)"),
        r.subject.as_ref().map(|s| s.chars().count()).unwrap_or(0),
        r.location.as_ref().map(|l| format!("есть ({} символов)", l.chars().count())).unwrap_or_else(|| "нет".into()),
        reminder.map(|m| format!("за {m} мин")).unwrap_or_else(|| "нет".into()),
        r.id.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into()),
    ))
}

/// Перечитывает окно `[start, end)` с сервера в кэш и печатает счётчики; возвращает строки кэша окна.
async fn refresh_calendar_window(t: &OwaTransport, store: &Store, account: AccountId, start: jiff::Timestamp, end: jiff::Timestamp) -> Result<Vec<CalendarRow>> {
    let started = std::time::Instant::now();
    let events = t.find_calendar_view(start, end).await.map_err(|e| anyhow!("FindItem CalendarView: {e}"))?;
    let (start_ms, end_ms) = (start.as_millisecond(), end.as_millisecond());
    store.replace_calendar_range(account, start_ms, end_ms, &events)?;
    let rows = store.calendar_events(account, start_ms, end_ms)?;
    println!("FindItem CalendarView {} – {}: {} событий за {} мс, в кэше окна {}", fmt_local(start_ms), fmt_local(end_ms), events.len(), started.elapsed().as_millis(), rows.len());
    Ok(rows)
}

/// Перечитывает окно дня события и печатает его строку из кэша (или что её нет).
async fn refresh_and_show(t: &OwaTransport, store: &Store, account: AccountId, at: jiff::Timestamp, id: &ItemId, expect_present: bool) -> Result<Option<CalendarRow>> {
    let (ds, de) = local_day_window(at)?;
    let rows = refresh_calendar_window(t, store, account, ds, de).await?;
    let found = rows.into_iter().find(|r| r.id.id == id.id);
    match (&found, expect_present) {
        (Some(r), true) => println!("  в окне дня есть: {}", describe_calendar_row(store, r)?),
        (Some(r), false) => println!("  ОШИБКА: событие всё ещё в окне дня: {}", describe_calendar_row(store, r)?),
        (None, true) => println!("  ОШИБКА: событие в окне дня не найдено"),
        (None, false) => println!("  в окне дня события нет (как и ожидалось)"),
    }
    Ok(found)
}

/// Тема события живой проверки записи в календарь.
const CALENDAR_CHECK_SUBJECT: &str = "[AIOWA] проверка календаря";
/// Места тестового события: при создании и после изменения.
const CALENDAR_CHECK_LOCATION: &str = "Кабинет AIOWA";
const CALENDAR_CHECK_LOCATION_2: &str = "Переговорная AIOWA 2";

/// Что проверяется у тестового события по `GetItem AllProperties` (`--probe`).
struct ProbeExpect<'a> {
    /// Ожидаемое место (`None` — места быть не должно).
    location: Option<&'a str>,
    /// Дата события на весь день: `StartWallClock` должен начинаться с её полуночи.
    all_day: Option<jiff::civil::Date>,
    /// Запись шла в контексте пояса пользователя: `StartTimeZoneId` не должен быть `UTC`.
    user_zone: bool,
}

/// Место из ответа: строка `Location` или `DisplayName` объекта, иначе значение расширенного
/// свойства `PidLidLocation` (`ExtendedProperty[].Value`).
fn probe_location(fields: &serde_json::Value) -> Option<String> {
    let clean = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(loc) = fields.get("Location") {
        let direct = loc.as_str().map(String::from).or_else(|| loc.get("DisplayName").and_then(|d| d.as_str()).map(String::from)).and_then(|s| clean(&s));
        if direct.is_some() {
            return direct;
        }
    }
    fields.get("ExtendedProperty").and_then(|e| e.as_array()).into_iter().flatten().find_map(|p| p.get("Value").and_then(|v| v.as_str()).and_then(clean))
}

/// `GetItem AllProperties` тестового события: печатает поля времени, поясов и места (это своё
/// событие с известным содержимым) и сверяет их с ожиданием. Возвращает, всё ли совпало.
async fn probe_fields(t: &OwaTransport, id: &ItemId, label: &str, expect: &ProbeExpect<'_>) -> Result<bool> {
    let started = std::time::Instant::now();
    let fields = t.probe_calendar_item_fields(id).await.map_err(|e| anyhow!("GetItem AllProperties ({label}): {e}"))?;
    println!("  GetItem AllProperties {label} за {} мс: {fields}", started.elapsed().as_millis());
    let zone_id = fields.get("StartTimeZoneId").and_then(|v| v.as_str()).unwrap_or("");
    let zone_ok = if expect.user_zone { zone_id.len() > 3 && fields.get("EndTimeZoneId").and_then(|v| v.as_str()).is_some_and(|z| z.len() > 3) } else { true };
    let all_day_ok = match expect.all_day {
        Some(d) => {
            let wall = fields.get("StartWallClock").and_then(|v| v.as_str()).unwrap_or("");
            fields.get("IsAllDayEvent").and_then(|v| v.as_bool()) == Some(true) && wall.starts_with(&format!("{d}T00:00:00"))
        }
        None => true,
    };
    let location = probe_location(&fields);
    let location_ok = location.as_deref() == expect.location;
    println!(
        "    пояс {} ({}), весь день {}, место {}",
        if zone_ok { "ок" } else { "НЕ ок" },
        if zone_id.is_empty() { "StartTimeZoneId нет" } else { zone_id },
        match expect.all_day {
            Some(_) if all_day_ok => "ок (StartWallClock — местная полночь даты)",
            Some(_) => "НЕ ок",
            None => "не проверяется",
        },
        match (expect.location, &location) {
            (Some(_), Some(_)) if location_ok => "совпадает",
            (Some(_), Some(_)) => "ДРУГОЕ",
            (Some(_), None) => "НЕТ",
            (None, None) => "снято",
            (None, Some(_)) => "НЕ снято",
        }
    );
    Ok(zone_ok && all_day_ok && location_ok)
}

/// `UpdateItem` тестового события без прерывания проверки: при отказе печатает ошибку и
/// возвращает `None`.
async fn try_update(t: &OwaTransport, id: &ItemId, label: &str, changes: &CalendarItemChanges, zone: Option<&str>) -> Option<ItemId> {
    let started = std::time::Instant::now();
    match t.update_calendar_item(id, changes, false, zone).await {
        Ok(updated) => {
            println!("UpdateItem ({label}): Ok за {} мс; ItemId {}, ChangeKey {}", started.elapsed().as_millis(), if updated.id == id.id { "тот же" } else { "другой" }, describe_change_key(id, &updated));
            Some(updated)
        }
        Err(e) => {
            println!("UpdateItem ({label}): ОТКАЗ за {} мс: {e}", started.elapsed().as_millis());
            None
        }
    }
}

/// Живая проверка одной сессией: пояс пользователя → создать (с местом) → FindItem → сменить
/// место и время (у всё-день — тему) → FindItem → снять место → FindItem → удалить навсегда →
/// FindItem. С `--probe` после каждой записи — `GetItem AllProperties` с `PidLidLocation`. При
/// сбое после создания событие всё равно удаляется. Четыре записи на сервер.
async fn calendar_check_flow(t: &OwaTransport, store: &Store, account: AccountId, date: jiff::civil::Date, all_day: bool, probe: bool) -> Result<()> {
    let tz = jiff::tz::TimeZone::system();
    let at = |h: i8, m: i8| -> Result<jiff::Timestamp> { Ok(date.at(h, m, 0, 0).to_zoned(tz.clone()).map_err(|e| anyhow!("{e}"))?.timestamp()) };
    let zone = calendar_time_zone(t, store, account).await?;
    let (start, end) = if all_day { (all_day_bound_date(date)?, all_day_bound_date(date.tomorrow().map_err(|e| anyhow!("{e}"))?)?) } else { (at(9, 0)?, at(9, 30)?) };
    let location = Some(CALENDAR_CHECK_LOCATION);
    let item = NewCalendarItem {
        subject: CALENDAR_CHECK_SUBJECT.into(),
        start,
        end,
        is_all_day: all_day,
        location: location.map(String::from),
        body_html: Some("<div>Проверка записи в календарь клиентом AIOWA. Событие будет удалено автоматически.</div>".into()),
        required: vec![],
        optional: vec![],
        reminder_minutes: Some(15),
        free_busy: FreeBusy::Tentative,
        sensitivity_private: false,
    };
    let started = std::time::Instant::now();
    let id = t.create_calendar_item(&item, zone.as_deref()).await.map_err(|e| anyhow!("CreateItem CalendarItem: {e}"))?;
    println!(
        "CreateItem CalendarItem: Ok за {} мс; ItemId {} символов, ChangeKey {}",
        started.elapsed().as_millis(),
        id.id.len(),
        id.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into())
    );
    let all_day_date_of = |ms: i64| jiff::Timestamp::from_millisecond(ms).ok().map(aiowa_core::all_day_civil_date);
    // Время строки кэша совпало с запросом: у всё-день — по датам ближайших полуночей, иначе по моментам.
    let time_matches = |row: &CalendarRow, s: jiff::Timestamp, e: jiff::Timestamp| if all_day { (all_day_date_of(row.start_at), all_day_date_of(row.end_at)) == (Some(aiowa_core::all_day_civil_date(s)), Some(aiowa_core::all_day_civil_date(e))) } else { row.start_at == s.as_millisecond() && row.end_at == e.as_millisecond() };
    let user_zone = zone.is_some();
    let outcome = async {
        let mut all_ok = true;
        if probe {
            all_ok &= probe_fields(t, &id, "после CreateItem", &ProbeExpect { location, all_day: all_day.then_some(date), user_zone }).await?;
        }
        let row = refresh_and_show(t, store, account, start, &id, true).await?.ok_or_else(|| anyhow!("созданное событие не пришло в FindItem окна дня"))?;
        let reminder_ok = store.calendar_reminder_minutes(row.calendar_pk)? == Some(15);
        let location_ok = row.location.as_deref() == location;
        println!(
            "  проверка создания: время {}, весь день {}, занятость Tentative {}, напоминание 15 {}, место {}",
            if time_matches(&row, start, end) { "совпало" } else { "НЕ совпало" },
            if row.is_all_day == all_day { "как задано" } else { "НЕ как задано" },
            if row.free_busy == "Tentative" { "принята" } else { "НЕ принята" },
            if reminder_ok { "есть" } else { "НЕТ" },
            match (location, &row.location) {
                (Some(_), Some(_)) if location_ok => "совпадает",
                (Some(_), Some(_)) => "ДРУГОЕ",
                (Some(_), None) => "НЕТ",
                (None, None) => "не задавалось",
                (None, Some(_)) => "ЕСТЬ, хотя не задавалось",
            }
        );
        all_ok &= time_matches(&row, start, end) && row.is_all_day == all_day && row.free_busy == "Tentative" && reminder_ok && location_ok;
        let mut current = row.id.clone();
        let mut calendar_pk = row.calendar_pk;
        // Изменение 1: место и время (у всё-день — тема, время не трогается).
        let (new_start, new_end) = if all_day { (start, end) } else { (at(10, 0)?, at(10, 45)?) };
        let changes = if all_day {
            CalendarItemChanges { subject: Some(format!("{CALENDAR_CHECK_SUBJECT} (изменено)")), location: Some(Some(CALENDAR_CHECK_LOCATION_2.into())), ..Default::default() }
        } else {
            CalendarItemChanges { start: Some(new_start), end: Some(new_end), location: Some(Some(CALENDAR_CHECK_LOCATION_2.into())), ..Default::default() }
        };
        match try_update(t, &current, "место и время", &changes, zone.as_deref()).await {
            Some(updated) => {
                current = updated;
                if probe {
                    all_ok &= probe_fields(t, &current, "после UpdateItem (место и время)", &ProbeExpect { location: Some(CALENDAR_CHECK_LOCATION_2), all_day: all_day.then_some(date), user_zone }).await?;
                }
                let row = refresh_and_show(t, store, account, new_start, &current, true).await?.ok_or_else(|| anyhow!("изменённое событие не пришло в FindItem окна дня"))?;
                let reminder_ok = store.calendar_reminder_minutes(row.calendar_pk)? == Some(15);
                let location_ok = row.location.as_deref() == Some(CALENDAR_CHECK_LOCATION_2);
                println!(
                    "  проверка изменения: время {}, место {}, напоминание {}",
                    if time_matches(&row, new_start, new_end) { "совпало" } else { "НЕ совпало" },
                    if location_ok { "совпадает" } else if row.location.is_some() { "ДРУГОЕ" } else { "НЕТ" },
                    if reminder_ok { "сохранилось" } else { "ПРОПАЛО" }
                );
                all_ok &= time_matches(&row, new_start, new_end) && location_ok && reminder_ok;
                current = row.id.clone();
                calendar_pk = row.calendar_pk;
            }
            None => all_ok = false,
        }
        // Изменение 2: снять место.
        match try_update(t, &current, "снятие места", &CalendarItemChanges { location: Some(None), ..Default::default() }, zone.as_deref()).await {
            Some(updated) => {
                current = updated;
                if probe {
                    all_ok &= probe_fields(t, &current, "после UpdateItem (место снято)", &ProbeExpect { location: None, all_day: all_day.then_some(date), user_zone }).await?;
                }
                let row = refresh_and_show(t, store, account, new_start, &current, true).await?.ok_or_else(|| anyhow!("событие без места не пришло в FindItem окна дня"))?;
                println!("  проверка снятия места: место {}", if row.location.is_none() { "снято" } else { "НЕ снято" });
                all_ok &= row.location.is_none();
                current = row.id.clone();
                calendar_pk = row.calendar_pk;
            }
            None => all_ok = false,
        }
        Ok::<(bool, ItemId, i64), anyhow::Error>((all_ok, current, calendar_pk))
    }
    .await;
    // Удаление навсегда — всегда, даже после сбоя проверок.
    let (checks_ok, current, calendar_pk) = match outcome {
        Ok(v) => v,
        Err(e) => {
            println!("Сбой после создания: {e}. Удаляю событие навсегда.");
            (false, ItemId { id: id.id.clone(), change_key: None }, 0)
        }
    };
    let started = std::time::Instant::now();
    t.delete_calendar_item_with(&current, DeleteMode::Hard, false).await.map_err(|e| anyhow!("DeleteItem HardDelete события: {e} (событие могло остаться в календаре!)"))?;
    println!("DeleteItem HardDelete: Ok за {} мс", started.elapsed().as_millis());
    if calendar_pk != 0 {
        store.remove_calendar_event(calendar_pk)?;
    }
    let gone = refresh_and_show(t, store, account, start, &current, false).await?.is_none();
    if checks_ok && gone {
        println!("Живая проверка календаря пройдена: создание, изменение, снятие места и удаление подтверждены.");
        Ok(())
    } else {
        bail!("живая проверка календаря не пройдена (см. строки с ОШИБКА/НЕ выше)")
    }
}

/// Имена тестовой папки живой проверки (`folder-check`).
const FOLDER_CHECK_NAME: &str = "AIOWA тест";
const FOLDER_CHECK_NAME_2: &str = "AIOWA тест 2";

/// Инкрементальная синхронизация иерархии в локальную базу (как `Engine::sync_hierarchy`), но с
/// возвратом самих изменений: по ним проверяется, что сервер показал созданную, переименованную
/// или удалённую папку. Недействительное состояние — одна полная выгрузка.
async fn refresh_hierarchy(t: &OwaTransport, store: &Store, account: AccountId) -> Result<Vec<FolderChange>> {
    let mut state = store.get_state(account, "hierarchy")?.map(SyncState);
    let mut out = Vec::new();
    let mut reset_once = false;
    for _ in 0..50 {
        let changes = match t.sync_folder_hierarchy(state.as_ref()).await {
            Ok(c) => c,
            Err(e) if e.invalidates_sync_state() && !reset_once => {
                println!("  SyncFolderHierarchy: состояние недействительно ({e}), полная выгрузка");
                reset_once = true;
                state = None;
                continue;
            }
            Err(e) => return Err(anyhow!("SyncFolderHierarchy: {e}")),
        };
        store.apply_hierarchy_batch(account, &changes.changes, &changes.state)?;
        let done = changes.includes_last || changes.changes.is_empty();
        state = Some(changes.state);
        out.extend(changes.changes);
        if done {
            break;
        }
    }
    Ok(out)
}

/// Что сервер сообщил о папке `id` в изменениях иерархии: `Create`, `Update`, `Delete` (последнее
/// упоминание) с именем папки у первых двух; `None` — папка не упоминалась.
fn hierarchy_mention<'a>(changes: &'a [FolderChange], id: &str) -> Option<(&'static str, Option<&'a str>)> {
    changes.iter().rev().find_map(|c| match c {
        FolderChange::Create(f) if f.id.id == id => Some(("Create", Some(f.display_name.as_str()))),
        FolderChange::Update(f) if f.id.id == id => Some(("Update", Some(f.display_name.as_str()))),
        FolderChange::Delete(fid) if fid.id == id => Some(("Delete", None)),
        _ => None,
    })
}

/// Строка папки для вставки в базу после `CreateFolder`: класс почтовый, счётчики нули.
fn new_mail_folder(id: &FolderId, parent_server_id: Option<&str>, display_name: &str) -> aiowa_core::Folder {
    aiowa_core::Folder {
        id: id.clone(),
        parent_id: parent_server_id.map(|p| FolderId { id: p.to_string(), change_key: None }),
        display_name: display_name.to_string(),
        distinguished: None,
        folder_class: Some(aiowa_transport_owa::protocol::MAIL_FOLDER_CLASS.to_string()),
        total_count: 0,
        unread_count: 0,
        child_folder_count: 0,
    }
}

/// Родитель для `CreateFolder`: по имени из базы или корень ящика (`msgfolderroot`). Возвращает
/// ссылку для сервера, `server_id` родителя для локальной строки и подпись для вывода.
fn resolve_parent(store: &Store, account: AccountId, parent: Option<&str>) -> Result<(FolderRef, Option<String>, String)> {
    match parent {
        Some(name) => {
            let f = store.resolve_folder(account, name)?.ok_or_else(|| anyhow!("папка «{name}» не найдена в локальной базе"))?;
            Ok((FolderRef::Id(FolderId { id: f.server_id.clone(), change_key: None }), Some(f.server_id), format!("папке «{}» (folder_pk {})", f.name, f.folder_pk)))
        }
        None => Ok((FolderRef::Distinguished(aiowa_core::DistinguishedFolder::MsgFolderRoot), store.msgfolderroot_server_id(account)?, "корне ящика (msgfolderroot)".to_string())),
    }
}

/// Лежит ли папка `folder_pk` внутри папки `ancestor_pk` (на любой глубине) по локальной базе.
fn folder_is_under(store: &Store, account: AccountId, folder_pk: i64, ancestor_pk: i64) -> Result<bool> {
    let folders = store.list_folders(account)?;
    let by_id: std::collections::HashMap<&str, &(i64, aiowa_core::Folder)> = folders.iter().map(|row| (row.1.id.id.as_str(), row)).collect();
    let mut cur = folders.iter().find(|(pk, _)| *pk == folder_pk).and_then(|(_, f)| f.parent_id.as_ref()).map(|p| p.id.as_str());
    for _ in 0..64 {
        let Some(pid) = cur else { return Ok(false) };
        let Some((pk, f)) = by_id.get(pid) else { return Ok(false) };
        if *pk == ancestor_pk {
            return Ok(true);
        }
        cur = f.parent_id.as_ref().map(|p| p.id.as_str());
    }
    Ok(false)
}

fn describe_folder_id(id: &FolderId) -> String {
    format!("FolderId {} символов, ChangeKey {}", id.id.len(), id.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into()))
}

/// Проверка Reply-To по свежим письмам папки (только чтение): один `GetItem` в форме `ItemPart` с
/// `message:ReplyTo` — принял ли сервер форму, у скольких писем есть ключ `ReplyTo`, у скольких он
/// непуст, форма значения без содержимого; затем обычный `get_items` по первым пяти — что разбор
/// доносит `reply_to` до `MessageFull`.
async fn reply_to_probe(t: &OwaTransport, store: &Store, account: AccountId, folder: &str, limit: usize) -> Result<()> {
    let f = store.resolve_folder(account, folder)?.ok_or_else(|| anyhow!("папка «{folder}» не найдена в локальной базе"))?;
    let rows = store.list_items(account, f.folder_pk, limit.clamp(1, 25))?;
    if rows.is_empty() {
        bail!("в папке «{}» нет писем в локальной базе", f.name);
    }
    let ids: Vec<ItemId> = rows.iter().map(|r| r.item_id.clone()).collect();
    let started = std::time::Instant::now();
    let probes = t.probe_reply_to(&ids).await.map_err(|e| anyhow!("GetItem ItemPart + message:ReplyTo отвергнут: {e}"))?;
    let errors = probes.iter().filter(|p| p.error.is_some()).count();
    let with_key = probes.iter().filter(|p| p.has_key).count();
    let non_empty = probes.iter().filter(|p| p.count > 0).count();
    let differing = probes.iter().filter(|p| p.differs_from_sender).count();
    println!(
        "GetItem ItemPart + message:ReplyTo по {} письмам «{}»: Ok за {} мс; отказов по письму {}, ключ ReplyTo есть у {}, непустой у {}, отличается от отправителя у {}; ключей у элемента {}",
        probes.len(),
        f.name,
        started.elapsed().as_millis(),
        errors,
        with_key,
        non_empty,
        differing,
        probes.iter().map(|p| p.item_keys).max().unwrap_or(0)
    );
    if let Some(p) = probes.iter().find(|p| p.count > 0) {
        println!("  форма непустого ReplyTo (строки — длинами): {}", p.shape);
    }
    if let Some(p) = probes.iter().find(|p| p.has_key && p.count == 0) {
        println!("  форма пустого ReplyTo: {}", p.shape);
    } else if with_key < probes.len() - errors {
        println!("  без Reply-To ключа ReplyTo в элементе нет (поле опускается)");
    }
    for p in probes.iter().filter(|p| p.error.is_some()).take(3) {
        println!("  отказ по письму: {}", p.error.as_deref().unwrap_or("?"));
    }
    let sample: Vec<ItemId> = ids.iter().take(5).cloned().collect();
    let started = std::time::Instant::now();
    let results = t.get_items(&sample, aiowa_transport::ItemFetchShape::WithUniqueBody).await.map_err(|e| anyhow!("GetItem (get_items): {e}"))?;
    let parsed_non_empty = results.iter().filter(|r| matches!(r, aiowa_transport::ItemResult::Ok(m) if !m.reply_to.is_empty())).count();
    println!("get_items WithUniqueBody по {} письмам: Ok за {} мс; с непустым reply_to {}", results.len(), started.elapsed().as_millis(), parsed_non_empty);
    Ok(())
}

/// Очередь списков вложений из консоли: порции до `limit` писем или до конца очереди, с паузами
/// как у окна (`paced`) или подряд. Отказ сервера останавливает прогон; итог печатается и тогда.
async fn attachment_lists_run(engine: &Engine, limit: usize, portion: usize, paced: bool) -> Result<()> {
    let started = std::time::Instant::now();
    let (mut portions, mut letters, mut lists, mut attachments, mut gone, mut empty, mut failed) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut network = std::time::Duration::ZERO;
    let mut slowest = std::time::Duration::ZERO;
    let mut finished = false;
    let mut stopped: Option<anyhow::Error> = None;
    while limit == 0 || letters < limit {
        let step_started = std::time::Instant::now();
        let step = match engine.attachment_lists_step(portion.clamp(1, 1000)).await {
            Ok(step) => step,
            Err(e) => {
                // Отказ по бюджету нагрузки — не поломка: положение очереди сохранено.
                let asked = match &e {
                    aiowa_sync::SyncError::Transport(t) => t.over_budget(),
                    _ => None,
                };
                stopped = Some(match asked {
                    Some(asked) => anyhow!(
                        "порция {}: сервер ограничил нагрузку учётной записи и просит подождать {} с; положение очереди сохранено, продолжать не раньше чем через {} мин",
                        portions + 1,
                        asked.as_secs(),
                        aiowa_sync::attachment_lists_rest(asked).as_secs() / 60
                    ),
                    None => anyhow!("порция {}: {e}", portions + 1),
                });
                break;
            }
        };
        if step.finished {
            finished = true;
            break;
        }
        if step.taken == 0 {
            println!("проход дошёл до конца и начинается сначала");
            continue;
        }
        let took = step_started.elapsed();
        network += took;
        slowest = slowest.max(took);
        portions += 1;
        letters += step.taken;
        lists += step.stored;
        attachments += step.attachments;
        gone += step.gone;
        empty += step.empty;
        failed += step.failed;
        if portions.is_multiple_of(10) {
            let reached = step.reached.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok()).map(|t| t.strftime("%Y-%m").to_string()).unwrap_or_default();
            println!("порций {portions}: писем {letters}, списков {lists}, вложений {attachments}, нет на сервере {gone}, пустых {empty}, отказов {failed}; дошли до {reached}; {} с", started.elapsed().as_secs());
        }
        if limit == 0 || letters < limit {
            // Без пауз порции идут подряд, пока счёт нагрузки транспорта не уйдёт в долг
            // (минут двенадцать работы); дальше — с его паузами.
            tokio::time::sleep(if paced { engine.attachment_lists_wait(took) } else { engine.load_pause() }).await;
        }
    }
    let secs = network.as_secs_f64().max(0.001);
    println!(
        "итог: порций {portions}, писем {letters}, списков записано {lists}, вложений {attachments}, нет на сервере {gone}, пустых списков {empty}, отказов {failed}; порции заняли {secs:.0} с ({:.0} писем в секунду), самая долгая {} мс, всего с паузами {} с; {}",
        letters as f64 / secs,
        slowest.as_millis(),
        started.elapsed().as_secs(),
        if finished {
            "очередь пуста"
        } else if stopped.is_some() {
            "очередь остановлена отказом"
        } else {
            "очередь не закончена"
        }
    );
    match stopped {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Проба списков вложений (docs/attachment-lists.md): только чтение, печатаются только счётчики.
async fn attachment_list_probe(t: &OwaTransport, store: &Store, account: AccountId, batches: &str, host: &str) -> Result<()> {
    use aiowa_transport::{ItemFetchShape, ItemResult};
    use aiowa_transport_owa::AttachmentListProbe;
    let sizes: Vec<usize> = batches.split(',').filter_map(|s| s.trim().parse().ok()).filter(|n| (1..=1000).contains(n)).collect();
    if sizes.is_empty() {
        bail!("--batches: нужны размеры пачек через запятую, каждая от 1 до 1000");
    }
    let acc = account.0;
    let rows = |sql: String| -> Result<Vec<String>> { Ok(store.debug_query(&sql)?.into_iter().skip(1).collect()) };
    let item = |id: &str| ItemId { id: id.to_string(), change_key: None };
    let brief = |e: &dyn std::fmt::Display| e.to_string().replace(host, "***").chars().take(200).collect::<String>();
    let unknown = format!("account_id = {acc} AND deleted = 0 AND has_attachments = 1 AND body_state = 0");
    let total: i64 = rows(format!("SELECT COUNT(*) FROM items WHERE {unknown}"))?.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    // Половина — самые свежие, половина — вразброс по всему ящику; в пачке они чередуются.
    let need = sizes.iter().sum::<usize>() + 50;
    let newest = rows(format!("SELECT server_id FROM items WHERE {unknown} ORDER BY COALESCE(received_at, sent_at) DESC LIMIT {}", need / 2))?;
    let spread = rows(format!("SELECT server_id FROM items WHERE {unknown} ORDER BY (item_pk * 7919) % 100003 LIMIT {}", need))?;
    let mut pool: Vec<ItemId> = Vec::with_capacity(need);
    let mut seen = std::collections::HashSet::new();
    let (mut a, mut b) = (newest.iter(), spread.iter());
    while pool.len() < need {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() {
            break;
        }
        for id in [x, y].into_iter().flatten() {
            if seen.insert(id.clone()) {
                pool.push(item(id));
            }
        }
    }
    println!("писем с вложениями без загруженного текста в базе: {total}; в пробу взято {}", pool.len());

    // 0. Выдача папки: даёт ли сервер список вложений без GetItem (базе не нужна).
    for (op, ms, r) in t.probe_attachments_in_listing(50).await {
        match r {
            Ok(p) => println!(
                "выдача папки, {op} + item:Attachments, «Входящие»: Ok за {ms} мс; писем {}, с отметкой HasAttachments {}, с ключом Attachments {}, вложений в списках {}, ключей в элементе до {}",
                p.items, p.with_flag, p.with_key, p.attachments, p.item_keys
            ),
            Err(e) => println!("выдача папки, {op} + item:Attachments: отвергнута за {ms} мс: {}", brief(&e)),
        }
    }
    if pool.len() < 50 {
        bail!("мало писем для пробы");
    }
    let sum = |p: &[AttachmentListProbe]| -> String {
        let n = |f: fn(&AttachmentListProbe) -> usize| p.iter().map(f).sum::<usize>();
        format!(
            "отказов по письму {}, с ключом Attachments {}, пустой список {}, вложений {} (файлов {}, встроенных {}, писем {}), без имени {}, без типа {}, без размера {}, HasAttachments дан у {}, ключей в элементе до {}",
            p.iter().filter(|x| x.error.is_some()).count(),
            p.iter().filter(|x| x.has_key).count(),
            p.iter().filter(|x| x.error.is_none() && x.files + x.inline == 0).count(),
            n(|x| x.raw_count),
            n(|x| x.files),
            n(|x| x.inline),
            n(|x| x.letters),
            n(|x| x.no_name),
            n(|x| x.no_type),
            n(|x| x.no_size),
            p.iter().filter(|x| x.has_attachments.is_some()).count(),
            p.iter().map(|x| x.item_keys).max().unwrap_or(0)
        )
    };

    // 1. Три формы запроса на одних и тех же 25 письмах: какая принята и сколько весит ответ.
    let first: Vec<ItemId> = pool.drain(..25).collect();
    let variants: [(&str, Option<&str>, bool); 3] = [("IdOnly + item:Attachments + item:HasAttachments", None, true), ("IdOnly + item:Attachments", None, false), ("MailListItem + item:Attachments", Some("MailListItem"), false)];
    let mut chosen: Option<(Option<&str>, bool)> = None;
    for (label, shape, flag) in variants {
        let started = std::time::Instant::now();
        match t.probe_attachment_lists(&first, shape, flag).await {
            Ok((p, bytes)) => {
                println!("форма «{label}», 25 писем: Ok за {} мс, ответ {bytes} байт; {}", started.elapsed().as_millis(), sum(&p));
                if let Some(x) = p.iter().find(|x| !x.shape.is_empty()) {
                    println!("  форма вложения (строки — длинами): {}", x.shape);
                }
                if let Some(x) = p.iter().find(|x| x.error.is_some()) {
                    println!("  отказ по письму: {}", brief(&x.error.clone().unwrap_or_default()));
                }
                if chosen.is_none() && p.len() == first.len() && p.iter().filter(|x| x.has_key).count() * 2 > p.len() {
                    chosen = Some((shape, flag));
                }
            }
            Err(e) => println!("форма «{label}»: отвергнута за {} мс: {}", started.elapsed().as_millis(), brief(&e)),
        }
    }
    let Some((shape, flag)) = chosen else { bail!("ни одна форма запроса не дала списков вложений") };

    // 2. Те же 25 писем формами приложения: список (без тел) и текст письма — для сравнения.
    let started = std::time::Instant::now();
    match t.get_items(&first, ItemFetchShape::Meta).await {
        Ok(r) => println!(
            "для сравнения, форма списка (MailListItem), 25 писем: Ok за {} мс; писем с непустым списком вложений {}",
            started.elapsed().as_millis(),
            r.iter().filter(|x| matches!(x, ItemResult::Ok(m) if !m.attachments.is_empty())).count()
        ),
        Err(e) => println!("форма списка: отказ: {}", brief(&e)),
    }
    let started = std::time::Instant::now();
    match t.get_items(&first, ItemFetchShape::WithUniqueBody).await {
        Ok(r) => {
            let ok: Vec<_> = r.iter().filter_map(|x| if let ItemResult::Ok(m) = x { Some(m) } else { None }).collect();
            println!(
                "для сравнения, форма текста (ItemPart), 25 писем: Ok за {} мс; прочитано {}, вложений {}, текста {} байт",
                started.elapsed().as_millis(),
                ok.len(),
                ok.iter().map(|m| m.attachments.len()).sum::<usize>(),
                ok.iter().map(|m| m.body.as_ref().and_then(|b| b.unique_body.as_ref()).map(String::len).unwrap_or(0)).sum::<usize>()
            );
        }
        Err(e) => println!("форма текста: отказ: {}", brief(&e)),
    }

    // 3. Пачки разного размера выбранной формой, каждый раз новые письма.
    let mut best: Option<(usize, f64)> = None;
    for size in sizes {
        if pool.len() < size {
            println!("пачка {size}: писем в пробе не осталось");
            break;
        }
        let ids: Vec<ItemId> = pool.drain(..size).collect();
        let started = std::time::Instant::now();
        match t.probe_attachment_lists(&ids, shape, flag).await {
            Ok((p, bytes)) => {
                let ms = started.elapsed().as_millis().max(1) as f64;
                let rate = p.len() as f64 * 1000.0 / ms;
                println!("пачка {size}: Ok за {ms:.0} мс ({rate:.0} писем в секунду), ответ {bytes} байт ({} на письмо), ответов {}; {}", bytes / p.len().max(1), p.len(), sum(&p));
                if p.len() == size && p.iter().all(|x| x.error.is_none()) && best.is_none_or(|(_, r)| rate > r) {
                    best = Some((size, rate));
                }
            }
            Err(e) => {
                println!("пачка {size}: отказ за {} мс: {}", started.elapsed().as_millis(), brief(&e));
                break;
            }
        }
    }

    // 4. Сверка: письма, у которых список вложений уже есть в базе.
    let known = rows(format!(
        "SELECT i.server_id, (SELECT COUNT(*) FROM attachments a WHERE a.item_pk = i.item_pk AND a.server_id NOT LIKE 'aiowa:%') FROM items i WHERE i.account_id = {acc} AND i.deleted = 0 AND i.has_attachments = 1 AND i.body_state = 1 ORDER BY COALESCE(i.received_at, i.sent_at) DESC LIMIT 50"
    ))?;
    let known: Vec<(ItemId, usize)> = known.iter().filter_map(|r| r.split_once('\t')).map(|(id, n)| (item(id), n.parse().unwrap_or(0))).collect();
    if !known.is_empty() {
        let ids: Vec<ItemId> = known.iter().map(|(id, _)| id.clone()).collect();
        match t.probe_attachment_lists(&ids, shape, flag).await {
            Ok((p, _)) if p.len() == known.len() => {
                let same = p.iter().zip(&known).filter(|(x, (_, n))| x.error.is_none() && x.files + x.inline == *n).count();
                println!("сверка с базой, {} писем с известным списком: число вложений совпало у {same}, отказов {}", known.len(), p.iter().filter(|x| x.error.is_some()).count());
            }
            Ok((p, _)) => println!("сверка с базой: ответов {} на {} писем", p.len(), known.len()),
            Err(e) => println!("сверка с базой: отказ: {}", brief(&e)),
        }
    }
    if let Some((size, rate)) = best {
        println!("лучшая пачка {size}: {rate:.0} писем в секунду; на {total} писем — около {:.0} с одних запросов", total as f64 / rate);
    }
    Ok(())
}

/// Живая проверка папок одной сессией: создать «AIOWA тест» в корне → иерархия → переименовать в
/// «AIOWA тест 2» → иерархия → удалить навсегда → иерархия. Удаление выполняется и после сбоя
/// промежуточных шагов, чтобы тестовая папка не осталась в ящике.
async fn folder_check_flow(t: &OwaTransport, store: &Store, account: AccountId) -> Result<()> {
    let pre = refresh_hierarchy(t, store, account).await?;
    println!("SyncFolderHierarchy до проверки: изменений {}", pre.len());
    let root = store.msgfolderroot_server_id(account)?;
    if let Some(existing) = store.resolve_folder(account, FOLDER_CHECK_NAME)?.or(store.resolve_folder(account, FOLDER_CHECK_NAME_2)?) {
        bail!("папка «{}» уже есть в ящике (folder_pk {}): удалите её вручную или командой folder-delete --permanent", existing.name, existing.folder_pk);
    }
    let started = std::time::Instant::now();
    let id = t.create_folder(&FolderRef::Distinguished(aiowa_core::DistinguishedFolder::MsgFolderRoot), FOLDER_CHECK_NAME).await.map_err(|e| anyhow!("CreateFolder: {e}"))?;
    println!("CreateFolder «{FOLDER_CHECK_NAME}» в msgfolderroot: Ok за {} мс; {}", started.elapsed().as_millis(), describe_folder_id(&id));
    // Локальная вставка — внутри блока с остальными шагами: её сбой тоже не должен оставить
    // тестовую папку в ящике. Ключ запоминается снаружи, чтобы и после сбоя убрать строку локально.
    let mut pk: Option<i64> = None;
    let outcome = async {
        let new_pk = store.insert_folder(account, &new_mail_folder(&id, root.as_deref(), FOLDER_CHECK_NAME))?;
        pk = Some(new_pk);
        let pk = new_pk;
        println!("  локально folder_pk {pk}, родитель {}", if root.is_some() { "корень из базы" } else { "неизвестен (NULL)" });
        let mut all_ok = true;
        let changes = refresh_hierarchy(t, store, account).await?;
        let seen = hierarchy_mention(&changes, &id.id);
        println!("  SyncFolderHierarchy после создания: изменений {}, тестовая папка: {}", changes.len(), seen.map(|(k, n)| format!("{k}{}", if n == Some(FOLDER_CHECK_NAME) { ", имя совпало" } else { ", имя ДРУГОЕ" })).unwrap_or_else(|| "НЕ упомянута".into()));
        all_ok &= matches!(seen, Some(("Create" | "Update", Some(FOLDER_CHECK_NAME))));
        let local = store.folder_by_pk(account, pk)?;
        all_ok &= local.as_ref().map(|f| f.name == FOLDER_CHECK_NAME).unwrap_or(false);
        println!("  в базе после иерархии: {}", local.map(|f| format!("есть, имя {}", if f.name == FOLDER_CHECK_NAME { "совпало" } else { "ДРУГОЕ" })).unwrap_or_else(|| "НЕТ".into()));

        let started = std::time::Instant::now();
        let renamed = t.rename_folder(&id, FOLDER_CHECK_NAME_2).await.map_err(|e| anyhow!("UpdateFolder: {e}"))?;
        println!("UpdateFolder «{FOLDER_CHECK_NAME_2}»: Ok за {} мс; в ответе {}, Id {}", started.elapsed().as_millis(), describe_folder_id(&renamed), if renamed.id == id.id { "тот же" } else { "ДРУГОЙ" });
        store.rename_folder_local(pk, FOLDER_CHECK_NAME_2, Some(&renamed))?;
        let changes = refresh_hierarchy(t, store, account).await?;
        let seen = hierarchy_mention(&changes, &renamed.id);
        println!("  SyncFolderHierarchy после переименования: изменений {}, тестовая папка: {}", changes.len(), seen.map(|(k, n)| format!("{k}{}", if n == Some(FOLDER_CHECK_NAME_2) { ", имя совпало" } else { ", имя ДРУГОЕ" })).unwrap_or_else(|| "НЕ упомянута".into()));
        all_ok &= matches!(seen, Some(("Create" | "Update", Some(FOLDER_CHECK_NAME_2))));
        let local = store.folder_by_pk(account, pk)?;
        all_ok &= local.as_ref().map(|f| f.name == FOLDER_CHECK_NAME_2).unwrap_or(false);
        println!("  в базе после иерархии: {}", local.map(|f| format!("есть, имя {}", if f.name == FOLDER_CHECK_NAME_2 { "совпало" } else { "ДРУГОЕ" })).unwrap_or_else(|| "НЕТ".into()));
        Ok::<(bool, FolderId), anyhow::Error>((all_ok, renamed))
    }
    .await;
    let (checks_ok, current) = match outcome {
        Ok(v) => v,
        Err(e) => {
            println!("Сбой после создания: {e}. Удаляю тестовую папку навсегда.");
            (false, FolderId { id: id.id.clone(), change_key: None })
        }
    };
    let started = std::time::Instant::now();
    t.delete_folder(&current, true).await.map_err(|e| anyhow!("DeleteFolder HardDelete: {e} (папка «AIOWA тест» могла остаться в ящике!)"))?;
    println!("DeleteFolder HardDelete: Ok за {} мс", started.elapsed().as_millis());
    if let Some(pk) = pk {
        match store.delete_folder_local(pk, None) {
            Ok(st) => println!("  локально: папок помечено {}, писем {}", st.folders, st.items),
            Err(e) => println!("  локально удалить не удалось: {e} (иерархия ниже поправит)"),
        }
    }
    let changes = refresh_hierarchy(t, store, account).await?;
    let seen = hierarchy_mention(&changes, &current.id);
    let gone_by_pk = match pk {
        Some(pk) => store.folder_by_pk(account, pk)?.is_none(),
        None => true,
    };
    let gone_locally = gone_by_pk && store.resolve_folder(account, FOLDER_CHECK_NAME)?.is_none() && store.resolve_folder(account, FOLDER_CHECK_NAME_2)?.is_none();
    println!(
        "  SyncFolderHierarchy после удаления: изменений {}, тестовая папка: {}; в базе {}",
        changes.len(),
        seen.map(|(k, _)| k.to_string()).unwrap_or_else(|| "не упомянута".into()),
        if gone_locally { "отсутствует" } else { "ЕЩЁ ЕСТЬ" }
    );
    let delete_ok = matches!(seen, Some(("Delete", _)) | None) && gone_locally;
    if checks_ok && delete_ok {
        println!("Живая проверка папок пройдена: создание, переименование и удаление подтверждены иерархией.");
        Ok(())
    } else {
        bail!("живая проверка папок не пройдена (см. строки с НЕ/ДРУГОЕ выше)")
    }
}

/// Лимиты вложений при отправке, как в композере окна.
const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_ATTACHMENTS_TOTAL_BYTES: u64 = 35 * 1024 * 1024;

/// Грубая проверка почтового адреса: одна `@`, непустые части, точка в домене, без пробелов.
fn looks_like_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !s.chars().any(char::is_whitespace) && !domain.contains('@')
}

/// Адреса из флагов: каждый флаг может содержать несколько адресов через запятую или точку с запятой.
fn split_addresses(values: &[String]) -> Vec<String> {
    values.iter().flat_map(|v| v.split([',', ';'])).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

fn participants(addresses: &[String]) -> Vec<Participant> {
    addresses.iter().map(|a| Participant { name: None, email: Some(a.clone()), routing_type: None }).collect()
}

/// Обычный текст в HTML: экранирование и `<div>` на строку (пустая строка — `<div><br></div>`, как в OWA).
fn text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    for line in text.lines() {
        let escaped: String = line.chars().map(|c| match c {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            c => c.to_string(),
        }).collect();
        if escaped.trim().is_empty() {
            out.push_str("<div><br></div>");
        } else {
            out.push_str("<div>");
            out.push_str(&escaped);
            out.push_str("</div>");
        }
    }
    out
}

/// MIME-тип по расширению файла для частых случаев; остальное — `application/octet-stream`.
fn content_type_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("txt") | Some("log") | Some("md") => "text/plain",
        Some("csv") => "text/csv",
        Some("htm") | Some("html") => "text/html",
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("zip") => "application/zip",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Читает вложения с проверкой лимитов.
fn load_attachments(paths: &[PathBuf]) -> Result<Vec<OutgoingAttachment>> {
    let mut out = Vec::with_capacity(paths.len());
    let mut total = 0u64;
    for p in paths {
        let bytes = std::fs::read(p).with_context(|| format!("не удалось прочитать вложение {}", p.display()))?;
        if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
            bail!("вложение {} больше {} МиБ", p.display(), MAX_ATTACHMENT_BYTES / 1024 / 1024);
        }
        total += bytes.len() as u64;
        if total > MAX_ATTACHMENTS_TOTAL_BYTES {
            bail!("вложения вместе больше {} МиБ", MAX_ATTACHMENTS_TOTAL_BYTES / 1024 / 1024);
        }
        let name = p.file_name().and_then(|n| n.to_str()).map(String::from).ok_or_else(|| anyhow!("у вложения {} нет имени файла", p.display()))?;
        out.push(OutgoingAttachment { content_id: None, name, content_type: Some(content_type_for(p).to_string()), bytes });
    }
    Ok(out)
}

/// Черновик → вложения → отправка. При отказе после создания черновика удаляет его навсегда
/// (если не `keep_draft`), чтобы в «Черновиках» не копились следы неудачных попыток.
async fn send_flow(t: &OwaTransport, msg: &OutgoingMessage, files: &[OutgoingAttachment], keep_draft: bool) -> Result<()> {
    let started = std::time::Instant::now();
    let draft = t.create_draft(&ComposeKind::New, msg).await.map_err(|e| anyhow!("CreateItem: {e}"))?;
    println!(
        "CreateItem: Ok за {} мс; ItemId {} символов, ChangeKey {}",
        started.elapsed().as_millis(),
        draft.id.len(),
        draft.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into())
    );
    let result = async {
        let mut current = draft.clone();
        if !files.is_empty() {
            let started = std::time::Instant::now();
            current = t.add_attachments(&draft, files, None).await.map_err(|e| anyhow!("CreateAttachment: {e}"))?;
            println!(
                "CreateAttachment: Ok, файлов {} за {} мс; RootItemId {}, RootItemChangeKey {}",
                files.len(),
                started.elapsed().as_millis(),
                if current.id == draft.id { "тот же" } else { "другой" },
                describe_change_key(&draft, &current)
            );
        }
        let started = std::time::Instant::now();
        t.send_draft(&current).await.map_err(|e| anyhow!("SendItem: {e}"))?;
        println!("SendItem: Ok за {} мс. Письмо отправлено, копия в «Отправленных».", started.elapsed().as_millis());
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        println!("Отправка не состоялась: {e}");
        if keep_draft {
            println!("Черновик оставлен на сервере в «Черновиках».");
        } else {
            let id = ItemId { id: draft.id.clone(), change_key: None };
            match t.delete_items(std::slice::from_ref(&id), DeleteMode::Hard).await {
                Ok(r) => match r.first() {
                    Some(WriteResult::Ok { .. }) => println!("Черновик удалён навсегда (DeleteItem HardDelete)."),
                    Some(WriteResult::Failed { code, message, .. }) => println!("Черновик не удалён: {code}: {message}"),
                    None => println!("Черновик не удалён: пустой ответ DeleteItem"),
                },
                Err(e2) => println!("Черновик не удалён: DeleteItem: {e2}"),
            }
        }
        return Err(e);
    }
    Ok(())
}

const DRAFT_CHECK_SUBJECT: &str = "[AIOWA] черновик";
const DRAFT_CHECK_SUBJECT_2: &str = "[AIOWA] черновик 2";
const DRAFT_CHECK_ATTACHMENT: &str = "aiowa-draft-check.txt";
/// Маркеры в теле черновика: по ним проверяется, что сервер вернул именно записанное тело
/// (HTML сервер нормализует, поэтому сравнивается не строка целиком, а наличие маркера).
const DRAFT_CHECK_MARK_1: &str = "AIOWA draft check 1";
const DRAFT_CHECK_MARK_2: &str = "AIOWA draft check 2";

/// Ожидание от `GetItem` черновика на шаге проверки.
struct DraftExpect<'a> {
    subject: &'a str,
    body_mark: &'a str,
    to: usize,
    files: usize,
}

/// Печатает сверку содержимого черновика с ожиданием: только счётчики и совпадения, без текста.
/// Возвращает, всё ли совпало.
fn check_draft(label: &str, d: &DraftContent, expect: &DraftExpect<'_>) -> bool {
    let files: Vec<_> = d.file_attachments().collect();
    let subject_ok = d.subject == expect.subject;
    let body_ok = d.body_html.contains(expect.body_mark);
    let to_ok = d.to.len() == expect.to && d.cc.is_empty() && d.bcc.is_empty();
    let files_ok = files.len() == expect.files && files.iter().all(|a| a.name.as_deref() == Some(DRAFT_CHECK_ATTACHMENT));
    let ok = subject_ok && body_ok && to_ok && files_ok;
    println!(
        "  {label}: тема {}, тело {} символов (маркер {}), Кому {} / Копия {} / Скрытая {}{}, вложений {} (файловых {}{}), ChangeKey {} — {}",
        if subject_ok { "совпала" } else { "ДРУГАЯ" },
        d.body_html.chars().count(),
        if body_ok { "найден" } else { "НЕ найден" },
        d.to.len(),
        d.cc.len(),
        d.bcc.len(),
        if to_ok { "" } else { " — НЕ как ожидалось" },
        d.attachments.len(),
        files.len(),
        files.iter().map(|a| format!(", {} байт, тип {}", a.size.map(|s| s.to_string()).unwrap_or_else(|| "?".into()), a.content_type.as_deref().unwrap_or("?"))).collect::<String>(),
        d.id.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into()),
        if ok { "ок" } else { "РАСХОЖДЕНИЕ" }
    );
    ok
}

/// Синхронизация папки «Черновики» в локальную базу: иерархия, элементы, тела и вложения за 90 дней
/// (вложения до 1 МиБ). Печатает счётчики отчёта.
async fn sync_drafts_folder(t: &OwaTransport, store: &Arc<Store>, account: AccountId) -> Result<()> {
    let opts = SyncOptions {
        folders: FolderSelection::Named(vec!["drafts".into()]),
        max_attachment_bytes: 1024 * 1024,
        ..SyncOptions::default()
    };
    let engine = Engine::new(Arc::new(t.clone()), store.clone(), account, Arc::new(AtomicBool::new(false)));
    let started = std::time::Instant::now();
    let r = engine.run(&opts).await.map_err(|e| anyhow!("синхронизация «Черновиков»: {e}"))?;
    println!(
        "  Sync «Черновики» за {} мс: пачек {}, писем создано {} / обновлено {} / удалено {}, тел загружено {} (ошибок {}, исчезло {}), вложений скачано {} (ошибок {})",
        started.elapsed().as_millis(),
        r.pages,
        r.items_created,
        r.items_updated,
        r.items_deleted,
        r.bodies_fetched,
        r.bodies_failed,
        r.bodies_gone,
        r.attachments_fetched,
        r.attachments_failed
    );
    Ok(())
}

/// Сверка строки тестового черновика в локальной базе после синхронизации. `expect_present` —
/// черновик должен быть (не удалён) с `to` получателями и `files` файловыми вложениями.
fn check_local_draft(store: &Store, account: AccountId, server_id: &str, expect_present: bool, to: usize, files: usize) -> Result<bool> {
    let Some((pk, deleted)) = store.item_pk_by_server_id(account, server_id)? else {
        println!("  в базе: строки черновика нет{}", if expect_present { " — НЕ как ожидалось" } else { " (ок)" });
        return Ok(!expect_present);
    };
    if deleted {
        println!("  в базе: item_pk {pk} помечен удалённым{}", if expect_present { " — НЕ как ожидалось" } else { " (ок)" });
        return Ok(!expect_present);
    }
    if !expect_present {
        println!("  в базе: item_pk {pk} ЕЩЁ ЕСТЬ и не удалён");
        return Ok(false);
    }
    let head = store.message_head(pk)?.ok_or_else(|| anyhow!("message_head({pk}) пуст"))?;
    let recipients = store.recipients(pk)?;
    let to_n = recipients.iter().filter(|r| r.kind == RecipientKind::To.as_i64()).count();
    let atts = store.attachments_of_item(pk)?;
    let files_rows: Vec<_> = atts.iter().filter(|a| !a.is_inline).collect();
    let body = store.message_body(pk)?;
    let ok = head.is_draft && to_n == to && files_rows.len() == files && body.is_some();
    println!(
        "  в базе: item_pk {pk}, папка {}, is_draft {}, has_attachments {}, received_at {}, sent_at {}, получателей Кому {} (всего {}), вложений {} (файловых {}, скачано {}, с текстом {}), тело {} — {}",
        head.folder_name.as_deref().unwrap_or("?"),
        head.is_draft,
        head.has_attachments,
        if head.received_at.is_some() { "есть" } else { "НЕТ" },
        if head.sent_at.is_some() { "есть" } else { "нет" },
        to_n,
        recipients.len(),
        atts.len(),
        files_rows.len(),
        files_rows.iter().filter(|a| a.fetched_at.is_some()).count(),
        files_rows.iter().filter(|a| a.text_len > 0).count(),
        match &body {
            Some(b) => format!("есть ({} символов текста)", b.text.as_deref().map(|t| t.chars().count()).unwrap_or(0)),
            None => "НЕТ".into(),
        },
        if ok { "ок" } else { "РАСХОЖДЕНИЕ" }
    );
    Ok(ok)
}

/// Живая проверка черновиков: CreateItem → CreateAttachment → GetItem → UpdateItem → GetItem →
/// DeleteAttachment → GetItem → DeleteItem HardDelete. Сбой после создания всё равно заканчивается
/// удалением черновика навсегда. `owner` — свой адрес (единственный получатель после обновления).
const ITEM_ATT_SUBJECT: &str = "[AIOWA] проверка п. 30";
const ITEM_ATT_INNER: &str = "[AIOWA] вложенное письмо п. 30";
const ITEM_ATT_MARK: &str = "VLOZHENO30";

/// Проба `item-attachment-check`: печатает только коды, типы, ключи и размеры.
async fn item_attachment_check(t: &OwaTransport, owner: &str, send: bool) -> Result<()> {
    use aiowa_transport_owa::protocol;
    use base64::Engine as _;
    use serde_json::{json, Value};
    let me = Participant { name: None, email: Some(owner.to_string()), routing_type: None };
    let msg = OutgoingMessage { to: if send { vec![me] } else { vec![] }, subject: ITEM_ATT_SUBJECT.into(), body_html: text_to_html("Тестовое письмо AIOWA: внутри вложенное письмо (п. 30)."), ..OutgoingMessage::default() };
    let draft = t.create_draft(&ComposeKind::New, &msg).await.map_err(|e| anyhow!("CreateItem: {e}"))?;
    println!("CreateItem: Ok");
    let outcome = async {
        let body = json!({
            "__type": "CreateAttachmentRequest:#Exchange",
            "ParentItemId": { "__type": "ItemId:#Exchange", "Id": draft.id, "ChangeKey": draft.change_key },
            "Attachments": [ {
                "__type": "ItemAttachment:#Exchange",
                "Name": ITEM_ATT_INNER,
                "Item": {
                    "__type": "Message:#Exchange",
                    "Subject": ITEM_ATT_INNER,
                    "Body": { "__type": "BodyContentType:#Exchange", "BodyType": "HTML", "Value": format!("<div>Текст вложенного письма, маркер {ITEM_ATT_MARK}.</div>") },
                    "ToRecipients": [ { "__type": "EmailAddress:#Exchange", "EmailAddress": owner } ],
                },
            } ],
        });
        let v = t.call("CreateAttachment", protocol::V_2017, body).await.map_err(|e| anyhow!("CreateAttachment ItemAttachment: {e}"))?;
        let m = protocol::response_messages(&v).into_iter().next().cloned().unwrap_or(Value::Null);
        println!("CreateAttachment ItemAttachment: {}; ответ {}", protocol::str_of(&m, "ResponseCode").unwrap_or("?"), protocol::json_shape(&m, 3));
        let current = protocol::parse_attachment_root(&m).unwrap_or_else(|| draft.clone());

        let d = t.get_draft(&current).await.map_err(|e| anyhow!("GetItem черновика: {e}"))?;
        for a in &d.attachments {
            println!("GetItem: вложение content_type {:?}, size {:?}, inline {}, имя {} символов, AttachmentId {} символов", a.content_type, a.size, a.is_inline, a.name.as_deref().map(|n| n.chars().count()).unwrap_or(0), a.id.len());
        }
        let att = d.attachments.first().ok_or_else(|| anyhow!("в черновике нет вложений"))?.id.clone();

        let body = json!({
            "__type": "GetAttachmentRequest:#Exchange",
            "AttachmentIds": [ { "__type": "AttachmentId:#Exchange", "Id": att } ],
            "AttachmentShape": { "__type": "AttachmentResponseShape:#Exchange", "IncludeMimeContent": true, "BodyType": "Best" },
        });
        match t.call("GetAttachment", protocol::V_2013, body).await {
            Ok(v) => {
                let m = protocol::response_messages(&v).into_iter().next().cloned().unwrap_or(Value::Null);
                let a = m.pointer("/Attachments/0").cloned().unwrap_or(Value::Null);
                println!("GetAttachment IncludeMimeContent: {}; вложение {}", protocol::str_of(&m, "ResponseCode").unwrap_or("?"), protocol::json_shape(&a, 2));
                match a.pointer("/Item/MimeContent/Value").and_then(Value::as_str) {
                    Some(b64) => match base64::engine::general_purpose::STANDARD.decode(b64) {
                        Ok(bytes) => {
                            let text = String::from_utf8_lossy(&bytes);
                            println!(
                                "  MimeContent: {} байт; CharacterSet {:?}; Subject: {}, MIME-Version: {}, Content-Type: {}, маркер в тексте: {}",
                                bytes.len(),
                                a.pointer("/Item/MimeContent/CharacterSet").and_then(Value::as_str),
                                text.contains("Subject:"),
                                text.contains("MIME-Version:"),
                                text.contains("Content-Type:"),
                                text.contains(ITEM_ATT_MARK)
                            );
                        }
                        Err(e) => println!("  MimeContent: не base64 ({e})"),
                    },
                    None => println!("  MimeContent нет в ответе"),
                }
            }
            Err(e) => println!("GetAttachment IncludeMimeContent: {e}"),
        }
        match t.get_attachment(&att, 10 * 1024 * 1024).await {
            Ok(c) => {
                let head = String::from_utf8_lossy(&c.bytes[..c.bytes.len().min(400)]).to_string();
                println!("Обычная загрузка (get_attachment): Ok, {} байт, content_type {:?}; похоже на письмо: {}", c.bytes.len(), c.content_type, head.contains("Subject:") || head.contains("MIME-Version:"));
            }
            Err(e) => println!("Обычная загрузка (get_attachment): {e}"),
        }
        Ok::<_, anyhow::Error>(d.id)
    }
    .await;
    let current = match &outcome {
        Ok(id) => id.clone(),
        Err(_) => draft.clone(),
    };
    if send && outcome.is_ok() {
        match t.send_draft(&current).await {
            Ok(()) => println!("SendItem на свой адрес: Ok"),
            Err(e) => println!("SendItem: {e} — черновик остался в «Черновиках»"),
        }
    } else {
        match t.delete_items(std::slice::from_ref(&current), DeleteMode::ToDeletedItems).await {
            Ok(_) => println!("DeleteItem черновика (в «Удалённые»): Ok"),
            Err(e) => println!("DeleteItem черновика: {e} — черновик остался в «Черновиках»!"),
        }
    }
    outcome.map(|_| ())
}

const SEND_CONFLICT_SUBJECT: &str = "[AIOWA] проверка п. 62";

/// Байты, которые не сжимаются: сервер не должен увидеть пустышку. Не случайные — повтор даёт то же.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Что сервер говорит о вложениях черновика: на сколько его размер больше файла и то же ли в нём
/// содержимое — по нему окно узнаёт уже загруженный файл (docs/obkatka.md п. 63).
async fn say_draft_files(t: &OwaTransport, id: &ItemId, files: &[OutgoingAttachment]) -> Result<()> {
    let draft = t.get_draft(id).await.map_err(|e| anyhow!("GetItem: {}", send_code(&e)))?;
    println!("GetItem: вложений {}, из них файлов {}", draft.attachments.len(), draft.file_attachments().count());
    for a in draft.file_attachments() {
        let Some(f) = files.iter().find(|f| Some(f.name.as_str()) == a.name.as_deref()) else {
            println!("  вложение с чужим именем");
            continue;
        };
        let len = f.bytes.len();
        match t.get_attachment(&a.id, len as u64 + 4096).await {
            Ok(got) => println!("  файл {len} байт: размер на сервере {:+}, содержимое {}", a.size.unwrap_or_default() - len as i64, if got.bytes == f.bytes { "то же" } else { "ДРУГОЕ" }),
            Err(e) => println!("  файл {len} байт: размер на сервере {:+}, не скачан: {}", a.size.unwrap_or_default() - len as i64, send_code(&e)),
        }
    }
    Ok(())
}

/// Код отказа без текста сервера: в тексте конфликта — адреса и свойства письма.
fn send_code(e: &aiowa_transport::TransportError) -> String {
    match e {
        aiowa_transport::TransportError::Server { code, .. } => format!("отказ {code}"),
        other => format!("ошибка {}", other.to_string().chars().take(80).collect::<String>()),
    }
}

/// Письма пробы узнаются по точной теме среди последних ста писем папки.
async fn send_conflict_cleanup(t: &OwaTransport) -> Result<()> {
    for (name, folder) in [("Входящие", aiowa_core::DistinguishedFolder::Inbox), ("Отправленные", aiowa_core::DistinguishedFolder::SentItems)] {
        let metas = t.find_recent_items(&FolderRef::Distinguished(folder), 100).await.map_err(|e| anyhow!("FindItem: {}", send_code(&e)))?;
        let ids: Vec<ItemId> = metas.into_iter().filter(|m| m.subject.as_deref() == Some(SEND_CONFLICT_SUBJECT)).map(|m| m.item_id).collect();
        let moved = if ids.is_empty() { Vec::new() } else { t.delete_items(&ids, DeleteMode::ToDeletedItems).await.map_err(|e| anyhow!("DeleteItem: {}", send_code(&e)))? };
        println!("«{name}»: писем пробы {}, убрано в «Удалённые» {}", ids.len(), moved.iter().filter(|r| r.is_ok()).count());
    }
    Ok(())
}

/// Проба `send-conflict-check`. Не ушедший черновик убирается в «Удалённые».
async fn send_conflict_check(t: &OwaTransport, owner: &str, big_kib: usize, age_s: u64, reply: bool, compare: bool) -> Result<()> {
    let me = Participant { name: None, email: Some(owner.to_string()), routing_type: None };
    let msg = OutgoingMessage { to: vec![me], subject: SEND_CONFLICT_SUBJECT.into(), body_html: text_to_html("Тестовое письмо AIOWA: большое вложение и немедленная отправка (п. 62)."), ..OutgoingMessage::default() };
    let file = |name: &str, len: usize, seed: u64| OutgoingAttachment { content_id: None, name: name.into(), content_type: None, bytes: noise(len, seed) };
    let files = [file("AIOWA проба большая.xlsx", big_kib * 1024 + 7, 11), file("AIOWA проба 30.xlsx", 30_281, 22), file("AIOWA проба 80.xlsx", 79_654, 33)];
    let kind = if reply {
        let inbox = FolderRef::Distinguished(aiowa_core::DistinguishedFolder::Inbox);
        let metas = t.find_recent_items(&inbox, 30).await.map_err(|e| anyhow!("FindItem: {}", send_code(&e)))?;
        let found = metas.into_iter().find(|m| m.subject.as_deref() == Some(SEND_CONFLICT_SUBJECT)).ok_or_else(|| anyhow!("во «Входящих» нет письма этой пробы — сначала прогон без --reply"))?;
        ComposeKind::Reply { reference: found.item_id }
    } else {
        ComposeKind::New
    };
    let draft = t.create_draft(&kind, &msg).await.map_err(|e| anyhow!("CreateItem: {}", send_code(&e)))?;
    println!("CreateItem: Ok, {}", if reply { "ответ" } else { "новое" });
    let outcome = async {
        if age_s > 0 {
            println!("Черновик лежит {age_s} с");
            tokio::time::sleep(std::time::Duration::from_secs(age_s)).await;
        }
        let updated = t.update_draft(&draft, &msg).await.map_err(|e| anyhow!("UpdateItem: {}", send_code(&e)))?;
        let started = std::time::Instant::now();
        let current = t.add_attachments(&updated, &files, None).await.map_err(|e| anyhow!("CreateAttachment: {}", send_code(&e)))?;
        println!("CreateAttachment: файлов {} за {} мс", files.len(), started.elapsed().as_millis());
        if compare {
            say_draft_files(t, &current, &files).await?;
        }
        let started = std::time::Instant::now();
        t.send_draft(&current).await.map_err(|e| anyhow!("SendItem: {} за {} мс", send_code(&e), started.elapsed().as_millis()))?;
        println!("SendItem: Ok за {} мс", started.elapsed().as_millis());
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if outcome.is_err() {
        let id = ItemId { id: draft.id.clone(), change_key: None };
        match t.delete_items(std::slice::from_ref(&id), DeleteMode::ToDeletedItems).await {
            Ok(_) => println!("Не ушло; черновик убран в «Удалённые»"),
            Err(e) => println!("Не ушло; черновик остался в «Черновиках»: {}", send_code(&e)),
        }
    }
    outcome
}

async fn draft_check_flow(t: &OwaTransport, store: &Arc<Store>, account: AccountId, owner: &str, sync_drafts: bool) -> Result<()> {
    let msg1 = OutgoingMessage { subject: DRAFT_CHECK_SUBJECT.into(), body_html: text_to_html(&format!("{DRAFT_CHECK_MARK_1}\n\nПервая версия тела.")), ..OutgoingMessage::default() };
    let file = OutgoingAttachment { content_id: None, name: DRAFT_CHECK_ATTACHMENT.into(), content_type: Some("text/plain".into()), bytes: format!("AIOWA draft-check {}\n", jiff::Timestamp::now()).into_bytes() };
    let started = std::time::Instant::now();
    let draft = t.create_draft(&ComposeKind::New, &msg1).await.map_err(|e| anyhow!("CreateItem: {e}"))?;
    println!("CreateItem (черновик без получателей): Ok за {} мс; ItemId {} символов, ChangeKey {}", started.elapsed().as_millis(), draft.id.len(), draft.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into()));
    let mut all_ok = true;
    let outcome = async {
        let started = std::time::Instant::now();
        let current = t.add_attachments(&draft, std::slice::from_ref(&file), None).await.map_err(|e| anyhow!("CreateAttachment: {e}"))?;
        println!("CreateAttachment ({} байт): Ok за {} мс; RootItemId {}, RootItemChangeKey {}", file.bytes.len(), started.elapsed().as_millis(), if current.id == draft.id { "тот же" } else { "ДРУГОЙ" }, describe_change_key(&draft, &current));

        let started = std::time::Instant::now();
        let d1 = t.get_draft(&current).await.map_err(|e| anyhow!("GetItem черновика: {e}"))?;
        println!("GetItem черновика после создания: Ok за {} мс", started.elapsed().as_millis());
        all_ok &= check_draft("содержимое", &d1, &DraftExpect { subject: DRAFT_CHECK_SUBJECT, body_mark: DRAFT_CHECK_MARK_1, to: 0, files: 1 });
        let att_id = d1.file_attachments().next().map(|a| a.id.clone()).ok_or_else(|| anyhow!("в черновике нет файлового вложения — нечего удалять"))?;

        let msg2 = OutgoingMessage {
            to: vec![Participant { name: None, email: Some(owner.to_string()), routing_type: None }],
            subject: DRAFT_CHECK_SUBJECT_2.into(),
            body_html: text_to_html(&format!("{DRAFT_CHECK_MARK_2}\n\nВторая версия тела: тема, тело и получатель изменены.")),
            ..OutgoingMessage::default()
        };
        let started = std::time::Instant::now();
        let updated = t.update_draft(&d1.id, &msg2).await.map_err(|e| anyhow!("UpdateItem черновика: {e}"))?;
        println!("UpdateItem (тема, тело, Кому = свой адрес): Ok за {} мс; Id {}, ChangeKey {}", started.elapsed().as_millis(), if updated.id == draft.id { "тот же" } else { "ДРУГОЙ" }, describe_change_key(&d1.id, &updated));
        let started = std::time::Instant::now();
        let d2 = t.get_draft(&updated).await.map_err(|e| anyhow!("GetItem черновика после UpdateItem: {e}"))?;
        println!("GetItem черновика после обновления: Ok за {} мс", started.elapsed().as_millis());
        all_ok &= check_draft("содержимое", &d2, &DraftExpect { subject: DRAFT_CHECK_SUBJECT_2, body_mark: DRAFT_CHECK_MARK_2, to: 1, files: 1 });
        all_ok &= d2.file_attachments().next().map(|a| a.id == att_id).unwrap_or(false);
        if d2.file_attachments().next().map(|a| a.id != att_id).unwrap_or(false) {
            println!("  AttachmentId после UpdateItem ДРУГОЙ (ожидался тот же)");
        }
        if sync_drafts {
            sync_drafts_folder(t, store, account).await?;
            all_ok &= check_local_draft(store, account, &draft.id, true, 1, 1)?;
        }

        let started = std::time::Instant::now();
        let after_delete = t.delete_attachments(std::slice::from_ref(&att_id)).await.map_err(|e| anyhow!("DeleteAttachment: {e}"))?;
        println!("DeleteAttachment: Ok за {} мс; RootItemId {}, RootItemChangeKey {}", started.elapsed().as_millis(), if after_delete.id == draft.id { "тот же" } else { "ДРУГОЙ" }, describe_change_key(&d2.id, &after_delete));
        all_ok &= after_delete.id == draft.id;
        let started = std::time::Instant::now();
        let d3 = t.get_draft(&after_delete).await.map_err(|e| anyhow!("GetItem черновика после DeleteAttachment: {e}"))?;
        println!("GetItem черновика после удаления вложения: Ok за {} мс", started.elapsed().as_millis());
        all_ok &= check_draft("содержимое", &d3, &DraftExpect { subject: DRAFT_CHECK_SUBJECT_2, body_mark: DRAFT_CHECK_MARK_2, to: 1, files: 0 });
        Ok::<ItemId, anyhow::Error>(d3.id)
    }
    .await;
    let current = match outcome {
        Ok(id) => id,
        Err(e) => {
            println!("Сбой после создания: {e}. Удаляю тестовый черновик навсегда.");
            all_ok = false;
            ItemId { id: draft.id.clone(), change_key: None }
        }
    };
    let started = std::time::Instant::now();
    let results = t.delete_items(std::slice::from_ref(&current), DeleteMode::Hard).await.map_err(|e| anyhow!("DeleteItem HardDelete: {e} (черновик «{DRAFT_CHECK_SUBJECT}» мог остаться в «Черновиках»!)"))?;
    match results.first() {
        Some(WriteResult::Ok { .. }) => println!("DeleteItem HardDelete: Ok за {} мс", started.elapsed().as_millis()),
        Some(WriteResult::Failed { code, message, .. }) => bail!("DeleteItem HardDelete: {code}: {message} (черновик мог остаться в «Черновиках»!)"),
        None => bail!("DeleteItem HardDelete: пустой ответ (черновик мог остаться в «Черновиках»!)"),
    }
    match t.get_draft(&ItemId { id: draft.id.clone(), change_key: None }).await {
        Err(aiowa_transport::TransportError::Server { code, .. }) if code == "ErrorItemNotFound" => println!("  GetItem по удалённому черновику: ErrorItemNotFound (ок)"),
        Err(e) => println!("  GetItem по удалённому черновику: {e} (ожидался ErrorItemNotFound)"),
        Ok(_) => {
            println!("  GetItem по удалённому черновику: ЕЩЁ ЧИТАЕТСЯ");
            all_ok = false;
        }
    }
    if sync_drafts {
        sync_drafts_folder(t, store, account).await?;
        all_ok &= check_local_draft(store, account, &draft.id, false, 0, 0)?;
    }
    if all_ok {
        println!("Живая проверка черновиков пройдена: создание, чтение, обновление, удаление вложения и удаление подтверждены.");
        Ok(())
    } else {
        bail!("живая проверка черновиков не пройдена (см. строки с НЕ/ДРУГОЙ/РАСХОЖДЕНИЕ выше)")
    }
}

// ---------------------------------------------------------------------------
// Последние письма папки (`aiowa recent-probe`, § 5m): только чтение, без значений в выводе

/// Формы `FindItem` для пробы поверх `protocol::find_recent_items_body`: подпись, версия схемы, тело.
fn recent_probe_forms(folder: &FolderRef, limit: u32) -> Vec<(&'static str, &'static str, serde_json::Value)> {
    use aiowa_transport_owa::protocol;
    let base = protocol::find_recent_items_body(folder, limit, 0);
    let mut bare_sort = base.clone();
    bare_sort["SortOrder"][0]["Path"]["FieldURI"] = serde_json::json!("DateTimeReceived");
    let mut list_shape = base.clone();
    list_shape["ItemShape"] = serde_json::json!({ "__type": "ItemResponseShape:#Exchange", "BaseShape": "IdOnly" });
    list_shape["ShapeName"] = serde_json::json!("MailListItem");
    vec![
        ("V2017_08_18, IdOnly + свойства SyncFolderItems, IndexedPageView, SortResults item:DateTimeReceived", protocol::V_2017, base.clone()),
        ("Exchange2013, та же форма", protocol::V_2013, base),
        ("V2017_08_18, сортировка по DateTimeReceived без префикса", protocol::V_2017, bare_sort),
        ("V2017_08_18, ShapeName MailListItem без AdditionalProperties", protocol::V_2017, list_shape),
    ]
}

/// Итог одной формы: форма ответа, порядок дат, совпадение с базой. `true` — сервер принял форму.
fn describe_recent(store: &Store, account: AccountId, folder_pk: i64, v: &serde_json::Value, limit: u32, prev_last: Option<(&str, Option<jiff::Timestamp>)>) -> Result<Option<(String, Option<jiff::Timestamp>)>> {
    use aiowa_transport_owa::protocol;
    let msgs = protocol::response_messages(v);
    let Some(first) = msgs.first() else {
        println!("    нет ResponseMessages: {}", protocol::json_shape(v, 2));
        return Ok(None);
    };
    if let Some((code, _)) = protocol::message_error(first) {
        println!("    отказ в сообщении ответа: {code}");
        return Ok(None);
    }
    let root = first.get("RootFolder").unwrap_or(first);
    let keys = |x: Option<&serde_json::Value>| x.and_then(serde_json::Value::as_object).map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default();
    println!("    сообщение: {} {}; ключи [{}]; RootFolder [{}]", protocol::str_of(first, "__type").unwrap_or("?"), protocol::str_of(first, "ResponseCode").unwrap_or("?"), keys(Some(first)), keys(first.get("RootFolder")));
    println!(
        "    TotalItemsInView {:?}, IncludesLastItemInRange {:?}, IndexedPagingOffset {:?}",
        protocol::i64_of(root, "TotalItemsInView"),
        root.get("IncludesLastItemInRange").and_then(serde_json::Value::as_bool),
        protocol::i64_of(root, "IndexedPagingOffset")
    );
    let raw = root.get("Items").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    let union: Vec<String> = protocol::key_union(&raw).into_iter().map(|(k, n)| format!("{k}:{n}")).collect();
    println!("    элементов {}; ключи элементов (ключ:сколько) {}", raw.len(), union.join(" "));
    let found = protocol::parse_find_items(first, limit);
    let items = &found.items;
    let id_lens: Vec<usize> = items.iter().map(|m| m.item_id.id.len()).collect();
    let ck_lens: Vec<usize> = items.iter().filter_map(|m| m.item_id.change_key.as_ref().map(String::len)).collect();
    let now = jiff::Timestamp::now();
    let age_h = |t: Option<jiff::Timestamp>| t.map(|t| t.duration_until(now).as_secs() / 3600);
    let violations = items.windows(2).filter(|w| matches!((w[0].received_at, w[1].received_at), (Some(a), Some(b)) if a < b)).count();
    let no_date = items.iter().filter(|m| m.received_at.is_none()).count();
    println!(
        "    разобрано {} (includes_last {}); длина Id {}–{}, ChangeKey {}–{}; без даты {}, нарушений порядка по убыванию {}; самое свежее {:?} ч назад, самое старое {:?} ч назад",
        items.len(),
        found.includes_last,
        id_lens.iter().min().unwrap_or(&0),
        id_lens.iter().max().unwrap_or(&0),
        ck_lens.iter().min().unwrap_or(&0),
        ck_lens.iter().max().unwrap_or(&0),
        no_date,
        violations,
        age_h(items.first().and_then(|m| m.received_at)),
        age_h(items.last().and_then(|m| m.received_at))
    );
    let n = |f: &dyn Fn(&aiowa_core::MessageMeta) -> bool| items.iter().filter(|m| f(m)).count();
    println!(
        "    поля: тема {}, отправитель {}, Sender {}, DisplayTo {}, беседа {}, InternetMessageId {}, класс {}, начало текста {}, размер {}, ParentFolderId {}; непрочитанных {}, с флагом {}, с вложениями {}, черновиков {}",
        n(&|m| m.subject.is_some()),
        n(&|m| m.from.is_some()),
        n(&|m| m.sender.is_some()),
        n(&|m| m.display_to.is_some()),
        n(&|m| m.conversation_id.is_some()),
        n(&|m| m.internet_message_id.is_some()),
        n(&|m| m.item_class.is_some()),
        n(&|m| m.preview.is_some()),
        n(&|m| m.size.is_some()),
        n(&|m| m.parent_folder_id.is_some()),
        n(&|m| !m.is_read),
        n(&|m| m.flag == aiowa_core::FlagStatus::Flagged),
        n(&|m| m.has_attachments),
        n(&|m| m.is_draft)
    );
    // Те же ли идентификаторы, что у SyncFolderItems: письма уже в базе (база — копия синхронизированной).
    let (mut in_db, mut deleted, mut same_ck, mut same_read, mut same_flag, mut same_folder) = (0, 0, 0, 0, 0, 0);
    for m in items {
        if let Some((pk, is_deleted)) = store.item_pk_by_server_id(account, &m.item_id.id)? {
            in_db += 1;
            if is_deleted {
                deleted += 1;
            }
            if let Some(r) = store.item_ref(pk)? {
                same_ck += usize::from(r.id.change_key == m.item_id.change_key);
                same_read += usize::from(r.is_read == m.is_read);
                same_flag += usize::from(r.is_flagged == (m.flag == aiowa_core::FlagStatus::Flagged));
                same_folder += usize::from(r.folder_pk == folder_pk);
            }
        }
    }
    println!("    в локальной базе по Id: {in_db} из {} (удалённых {deleted}); совпали ChangeKey {same_ck}, прочитанность {same_read}, флаг {same_flag}, папка {same_folder}", items.len());
    if let Some((prev_id, prev_date)) = prev_last {
        let overlap = items.iter().any(|m| m.item_id.id == prev_id);
        let continues = match (prev_date, items.first().and_then(|m| m.received_at)) {
            (Some(a), Some(b)) => b <= a,
            _ => false,
        };
        println!("    стык со страницей 1: последнее письмо первой страницы во второй {}, первое второй не новее последнего первой {}", if overlap { "есть" } else { "нет" }, if continues { "да" } else { "нет" });
    }
    Ok(items.last().map(|m| (m.item_id.id.clone(), m.received_at)))
}

/// `aiowa recent-probe`: по каждой папке — формы `FindItem` по очереди, затем вторая страница
/// первой принятой формой. Только чтение; в выводе нет тем, адресов и имён.
async fn recent_probe(t: &OwaTransport, store: &Store, account: AccountId, folders: &str, limit: u32) -> Result<()> {
    let limit = limit.clamp(1, 1000);
    for name in folders.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let f = store.resolve_folder(account, name)?.ok_or_else(|| anyhow!("папка «{name}» не найдена в локальной базе"))?;
        println!("Папка {name} (#{}, писем по счётчику {}), страница {limit}:", f.folder_pk, f.total_count);
        let folder_ref = FolderRef::Id(FolderId { id: f.server_id.clone(), change_key: None });
        let mut accepted: Option<(&str, serde_json::Value, String, Option<jiff::Timestamp>)> = None;
        for (label, version, body) in recent_probe_forms(&folder_ref, limit) {
            let started = std::time::Instant::now();
            let result = t.call("FindItem", version, body.clone()).await;
            let ms = started.elapsed().as_millis();
            match result {
                Err(e) => println!("  {label}: отказ {} за {ms} мс", transport_error_code(&e)),
                Ok(v) => {
                    println!("  {label}: ответ за {ms} мс");
                    if let Some((last_id, last_date)) = describe_recent(store, account, f.folder_pk, &v, limit, None)?
                        && accepted.is_none()
                    {
                        accepted = Some((version, body, last_id, last_date));
                    }
                }
            }
        }
        let Some((version, mut body, last_id, last_date)) = accepted else {
            println!("  ни одна форма не принята");
            continue;
        };
        body["Paging"]["Offset"] = serde_json::json!(limit);
        let started = std::time::Instant::now();
        match t.call("FindItem", version, body).await {
            Err(e) => println!("  вторая страница (Offset {limit}): отказ {}", transport_error_code(&e)),
            Ok(v) => {
                println!("  вторая страница (Offset {limit}, {version}): ответ за {} мс", started.elapsed().as_millis());
                describe_recent(store, account, f.folder_pk, &v, limit, Some((&last_id, last_date)))?;
            }
        }
    }
    Ok(())
}

fn keyring_entry(user: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, user).map_err(|e| anyhow!("keyring: {e}"))
}

fn load_password(user: &str) -> Result<SecretString> {
    let pw = keyring_entry(user)?.get_password().map_err(|e| anyhow!("пароль не найден в диспетчере учётных данных ({e}); выполните: aiowa set-password"))?;
    Ok(SecretString::from(pw))
}

/// Тот же путь, что у окна: хост и логин очищены до допустимых имён каталогов (`host:port` → `host_port`).
fn default_db_path(host: &str, user: &str) -> PathBuf {
    aiowa_store::default_db_path(host, user)
}

// ---------------------------------------------------------------------------
// Справочник организации (`aiowa directory`, § 5l): только чтение, без значений в выводе

/// Код ошибки транспорта без текста сервера (текст может повторять запрос или имя).
fn transport_error_code(e: &TransportError) -> String {
    match e {
        TransportError::Server { code, .. } => code.clone(),
        // Текст отказа сервера (FaultMessage) — с маской на всём, что похоже на адрес.
        TransportError::Protocol { op, status, raw } => {
            let masked: Vec<&str> = raw.split_whitespace().map(|w| if w.contains('@') { "<адрес>" } else { w }).collect();
            format!("{op}: HTTP {status}: {}", truncate(&masked.join(" "), 200))
        }
        TransportError::Throttled { retry_after } => format!("Throttled {retry_after:?}"),
        TransportError::Network(_) => "Network".into(),
        TransportError::Connect(_) => "Connect".into(),
        TransportError::AuthFailed(_) => "AuthFailed".into(),
        other => other.to_string(),
    }
}

/// Сводка записей справочника без значений: сколько записей с каждым полем и виды.
fn describe_people(people: &[DirectoryPerson]) -> String {
    let n = |f: &dyn Fn(&DirectoryPerson) -> bool| people.iter().filter(|p| f(p)).count();
    let mut kinds: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for p in people {
        *kinds.entry(p.kind.key()).or_default() += 1;
    }
    let kinds: Vec<String> = kinds.into_iter().map(|(k, c)| format!("{k} {c}")).collect();
    format!(
        "записей {}: SMTP {}, имя {}, должность {}, отдел {}, компания {}, офис {}, рабочий тел. {}, мобильный {}, псевдоним {}; виды: {}",
        people.len(),
        n(&|p| p.email_key().is_some()),
        n(&|p| p.display_name.is_some()),
        n(&|p| p.title.is_some()),
        n(&|p| p.department.is_some()),
        n(&|p| p.company.is_some()),
        n(&|p| p.office.is_some()),
        n(&|p| p.business_phone.is_some()),
        n(&|p| p.mobile_phone.is_some()),
        n(&|p| p.alias.is_some()),
        if kinds.is_empty() { "нет".to_string() } else { kinds.join(", ") }
    )
}

/// Ключи объектов с числом объектов, где ключ есть: `Ключ×N, …`.
fn keys_line(items: &[serde_json::Value]) -> String {
    let keys = aiowa_transport_owa::protocol::key_union(items);
    if keys.is_empty() {
        return "нет".into();
    }
    keys.iter().map(|(k, n)| format!("{k}×{n}")).collect::<Vec<_>>().join(", ")
}

/// Вложенные объекты `key` записей массива (для ключей `EmailAddress`, `Mailbox`, `Contact`).
fn nested(items: &[serde_json::Value], key: &str) -> Vec<serde_json::Value> {
    items.iter().filter_map(|v| v.get(key)).filter(|v| v.is_object()).cloned().collect()
}

/// Латиница для слова кириллицы (упрощённо): чтобы узнать фамилию в имени по адресу.
fn translit(word: &str) -> String {
    let mut out = String::new();
    for c in word.to_lowercase().chars() {
        if c.is_ascii_alphabetic() {
            out.push(c);
            continue;
        }
        out.push_str(match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'ё' | 'э' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "sch",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            _ => "",
        });
    }
    out
}

/// Скалярные поля объекта без значений строк: `Ключ=str(N)`, числа и признаки как есть.
fn scalar_fields(v: &serde_json::Value) -> String {
    v.as_object()
        .map(|o| o.iter().filter(|(_, x)| !x.is_array() && !x.is_object()).map(|(k, x)| format!("{k}={}", if x.is_string() { aiowa_transport_owa::protocol::json_shape(x, 0) } else { x.to_string() })).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

/// Фамилия владельца ящика для живой проверки: слово имени из «Отправленных» (три буквы и
/// длиннее), чья латиница дольше всех совпадает с началом собственного адреса; при равенстве —
/// первое. Возвращает слово и описание выбора без значений.
fn owner_surname(store: &Store, account: AccountId) -> Result<(String, String)> {
    let name = store.own_display_name(account)?.ok_or_else(|| anyhow!("имени владельца нет в «Отправленных» локальной базы: задайте --query"))?;
    let local = store.own_addresses(account)?.first().and_then(|a| a.split('@').next().map(str::to_string)).unwrap_or_default();
    let words: Vec<&str> = name.split(|c: char| c.is_whitespace() || c == ',').filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 3).collect();
    let common = |w: &str| translit(w).chars().zip(local.chars()).take_while(|(a, b)| a == b).count();
    let (index, word) = words.iter().enumerate().max_by(|a, b| common(a.1).cmp(&common(b.1)).then(b.0.cmp(&a.0))).ok_or_else(|| anyhow!("в имени владельца нет слов длиннее двух букв: задайте --query"))?;
    let how = format!("слово {} из {} имени владельца из «Отправленных», {} символов, совпадение с адресом {} букв", index + 1, words.len(), word.chars().count(), common(word));
    Ok((word.to_string(), how))
}

/// Один поиск `FindPeople` с печатью формы ответа без значений; найденное — в кэш.
async fn directory_find(t: &OwaTransport, store: &Store, account: AccountId, label: &str, query: &str, max: usize) -> Vec<DirectoryPerson> {
    use aiowa_transport_owa::protocol;
    let started = std::time::Instant::now();
    let v = match t.find_people_value(query, max).await {
        Ok(v) => v,
        Err(e) => {
            println!("FindPeople ({label}, {} символов): отказ {} за {} мс", query.chars().count(), transport_error_code(&e), started.elapsed().as_millis());
            return Vec::new();
        }
    };
    let ms = started.elapsed().as_millis();
    let body = v.get("Body").cloned().unwrap_or_default();
    println!("FindPeople ({label}, {} символов, max {max}): {ms} мс, ответ {} байт", query.chars().count(), v.to_string().len());
    println!("  Body: ключи [{}]; ResponseClass {}, ResponseCode {}", body.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default(), protocol::str_of(&body, "ResponseClass").unwrap_or("?"), protocol::str_of(&body, "ResponseCode").unwrap_or("?"));
    for key in ["TotalNumberOfPeopleInView", "FirstMatchingRowIndex", "FirstLoadedRowIndex"] {
        if let Some(n) = body.get(key) {
            println!("  {key}: {n}");
        }
    }
    let people_raw = protocol::find_people_array(&v).cloned().unwrap_or_default();
    let array_key = ["ResultSet", "People", "Personas"].into_iter().find(|k| body.get(*k).is_some_and(serde_json::Value::is_array)).unwrap_or("нет в Body");
    println!("  записи (массив {array_key}): {}; ключи: {}", people_raw.len(), keys_line(&people_raw));
    println!("  записи[].EmailAddress: ключи: {}", keys_line(&nested(&people_raw, "EmailAddress")));
    for key in ["EmailAddresses", "Titles", "Departments", "OfficeLocations", "BusinessPhoneNumbers", "MobilePhones", "PhoneNumber", "CompanyNames"] {
        if let Some(x) = people_raw.iter().find_map(|p| p.get(key)) {
            println!("  форма {key}: {}", protocol::json_shape(x, 3));
        }
    }
    let persona_types: std::collections::BTreeMap<String, usize> = people_raw.iter().fold(Default::default(), |mut m, p| {
        *m.entry(protocol::str_of(p, "PersonaType").or_else(|| protocol::str_of(p, "PersonaTypeString")).unwrap_or("нет").to_string()).or_default() += 1;
        m
    });
    let mailbox_types: std::collections::BTreeMap<String, usize> = people_raw.iter().fold(Default::default(), |mut m, p| {
        *m.entry(p.pointer("/EmailAddress/MailboxType").and_then(serde_json::Value::as_str).unwrap_or("нет").to_string()).or_default() += 1;
        m
    });
    println!("  PersonaType(String): {persona_types:?}; EmailAddress.MailboxType: {mailbox_types:?}");
    if let Some(first) = people_raw.first() {
        println!("  форма первой записи: {}", protocol::json_shape(first, 4));
    }
    match OwaTransport::find_people_result(&v, max) {
        Ok(people) => {
            println!("  разобрано: {}", describe_people(&people));
            match store.upsert_directory_people(account, &people) {
                Ok(n) => println!("  в кэш справочника записано {n}"),
                Err(e) => println!("  кэш справочника: ошибка {e}"),
            }
            people
        }
        Err(e) => {
            println!("  разбор: отказ {}", transport_error_code(&e));
            Vec::new()
        }
    }
}

/// `ResolveNames` с печатью формы ответа без значений; найденное — в кэш.
async fn directory_resolve(t: &OwaTransport, store: &Store, account: AccountId, label: &str, query: &str, full: bool) -> Vec<DirectoryPerson> {
    use aiowa_transport_owa::protocol;
    let started = std::time::Instant::now();
    let v = match t.resolve_names_value(query, full).await {
        Ok(v) => v,
        Err(e) => {
            println!("ResolveNames ({label}, полные данные: {full}): отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis());
            return Vec::new();
        }
    };
    let ms = started.elapsed().as_millis();
    let msgs = protocol::response_messages(&v);
    let msg = msgs.first().map(|m| (*m).clone()).unwrap_or_default();
    println!(
        "ResolveNames ({label}, {} символов, полные данные: {full}): {ms} мс, ответ {} байт; сообщение {} {} {}",
        query.chars().count(),
        v.to_string().len(),
        protocol::str_of(&msg, "__type").unwrap_or("без __type"),
        protocol::str_of(&msg, "ResponseClass").unwrap_or("?"),
        protocol::str_of(&msg, "ResponseCode").unwrap_or("?")
    );
    println!("  ключи сообщения: [{}]", msg.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default());
    if let Some(set) = msg.get("ResolutionSet") {
        println!("  ResolutionSet: {} [{}]", if set.is_array() { "массив" } else { "объект" }, scalar_fields(set));
    }
    let res = protocol::resolutions_array(&msg).cloned().unwrap_or_default();
    println!("  Resolutions: {}; ключи: {}", res.len(), keys_line(&res));
    println!("  Mailbox: ключи: {}", keys_line(&nested(&res, "Mailbox")));
    let contacts = nested(&res, "Contact");
    println!("  Contact: ключи: {}", keys_line(&contacts));
    let mailbox_types: std::collections::BTreeMap<String, usize> = res.iter().fold(Default::default(), |mut m, r| {
        *m.entry(r.pointer("/Mailbox/MailboxType").and_then(serde_json::Value::as_str).unwrap_or("нет").to_string()).or_default() += 1;
        m
    });
    println!("  Mailbox.MailboxType: {mailbox_types:?}");
    if let Some(c) = contacts.first() {
        for key in ["PhoneNumbers", "EmailAddresses", "PhysicalAddresses", "ContactSource", "Manager", "DirectReports"] {
            if let Some(x) = c.get(key) {
                println!("  форма Contact.{key}: {}", protocol::json_shape(x, 3));
            }
        }
        let phone_keys: Vec<String> = c.get("PhoneNumbers").map(|p| match p {
            serde_json::Value::Array(a) => a.iter().filter_map(|e| protocol::str_of(e, "Key").map(String::from)).collect(),
            serde_json::Value::Object(o) => o.keys().cloned().collect(),
            _ => vec![],
        }).unwrap_or_default();
        if !phone_keys.is_empty() {
            println!("  виды телефонов первой записи: {}", phone_keys.join(", "));
        }
    }
    // Сколько записей с непустым телефоном каждого вида (только счётчики).
    let mut filled: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for c in &contacts {
        if let Some(a) = c.get("PhoneNumbers").and_then(serde_json::Value::as_array) {
            for e in a {
                let non_empty = e.get("PhoneNumber").or_else(|| e.get("Value")).and_then(serde_json::Value::as_str).is_some_and(|s| !s.trim().is_empty());
                *filled.entry(protocol::str_of(e, "Key").unwrap_or("?").to_string()).or_default() += usize::from(non_empty);
            }
        }
    }
    if !filled.is_empty() {
        println!("  непустые телефоны по видам (из {} записей): {filled:?}", contacts.len());
    }
    let filled_fields: Vec<String> = ["JobTitle", "Department", "CompanyName", "OfficeLocation", "Alias", "Manager", "Notes"]
        .iter()
        .map(|k| format!("{k} {}", contacts.iter().filter(|c| c.get(*k).and_then(serde_json::Value::as_str).is_some_and(|s| !s.trim().is_empty())).count()))
        .collect();
    if !contacts.is_empty() {
        println!("  непустые поля Contact: {}", filled_fields.join(", "));
    }
    match OwaTransport::resolve_names_result(&v) {
        Ok(people) => {
            println!("  разобрано: {}", describe_people(&people));
            match store.upsert_directory_people(account, &people) {
                Ok(n) => println!("  в кэш справочника записано {n}"),
                Err(e) => println!("  кэш справочника: ошибка {e}"),
            }
            people
        }
        Err(e) => {
            println!("  разбор: отказ {}", transport_error_code(&e));
            Vec::new()
        }
    }
}

/// Кандидаты в списки рассылки из локальной базы: частые получатели «Кому» и «Копии», от которых
/// нет ни одного письма (адреса не печатаются).
fn dl_candidates(store: &Store, account: AccountId, n: usize) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT lower(r.email) AS e, COUNT(*) AS n FROM recipients r JOIN items i ON i.item_pk = r.item_pk
          WHERE i.account_id = {a} AND r.kind IN (1, 2) AND r.email LIKE '%@%'
            AND NOT EXISTS (SELECT 1 FROM items x WHERE x.account_id = {a} AND lower(x.from_email) = lower(r.email))
          GROUP BY e ORDER BY n DESC LIMIT {n}",
        a = account.0
    );
    Ok(store.debug_query(&sql)?.into_iter().skip(1).filter_map(|line| line.split('\t').next().map(String::from)).collect())
}

/// Свойства записи `FindPeople`, которые проверяет `--probe-shapes`: по одному и вместе.
const PERSONA_PROBE_FIELDS: &[&str] = &["persona:Title", "persona:Department", "persona:OfficeLocations", "persona:BusinessPhoneNumbers", "persona:MobilePhones", "persona:Alias", "persona:PersonaType"];

/// Проверка форм справочника (`--probe-shapes`): какие `AdditionalProperties` записи `FindPeople`
/// сервер принимает и под какими ключами отдаёт, и сколько весит `ContactDataShape: Default`
/// у `ResolveNames` против `AllProperties`. Печатаются только коды, ключи, счётчики и длины.
async fn directory_probe_shapes(t: &OwaTransport, query: &str) {
    use aiowa_transport_owa::protocol;
    let base = match t.call("FindPeople", protocol::V_2017, protocol::find_people_body(query, 5)).await {
        Ok(v) => v,
        Err(e) => {
            println!("Проба форм: базовый FindPeople отказ {}", transport_error_code(&e));
            return;
        }
    };
    let base_keys: std::collections::BTreeSet<String> = protocol::find_people_array(&base).map(|a| protocol::key_union(a).into_iter().map(|(k, _)| k).collect()).unwrap_or_default();
    let mut accepted: Vec<&str> = Vec::new();
    println!("Проба AdditionalProperties у FindPeople (3 буквы, max 5; базовых ключей {}):", base_keys.len());
    for &f in PERSONA_PROBE_FIELDS {
        if probe_persona_fields(t, query, &base_keys, &[f], f).await {
            accepted.push(f);
        }
    }
    if accepted.len() > 1 {
        probe_persona_fields(t, query, &base_keys, &accepted, "все принятые вместе").await;
    }
    for shape in ["Default", "AllProperties"] {
        let started = std::time::Instant::now();
        match t.call("ResolveNames", protocol::V_2017, protocol::resolve_names_body_shaped(query, Some(shape))).await {
            Ok(v) => {
                let ms = started.elapsed().as_millis();
                let msgs = protocol::response_messages(&v);
                let msg = msgs.first().map(|m| (*m).clone()).unwrap_or_default();
                let res = protocol::resolutions_array(&msg).cloned().unwrap_or_default();
                println!("ResolveNames ContactDataShape {shape}: {ms} мс, ответ {} байт, {} {}, записей {}; Contact: {}", v.to_string().len(), protocol::str_of(&msg, "ResponseClass").unwrap_or("?"), protocol::str_of(&msg, "ResponseCode").unwrap_or("?"), res.len(), keys_line(&nested(&res, "Contact")));
            }
            Err(e) => println!("ResolveNames ContactDataShape {shape}: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis()),
        }
    }
}

/// Проба фото и оргструктуры (`--probe-photo`): `ResolveNames AllProperties` по адресу `first` и
/// частым отправителям того же домена из локальной базы (сколько с фото, размер и вид, формы
/// руководителя и подчинённых), затем GET фото по первому адресу с фото и по несуществующему.
/// Адреса и значения в вывод не идут.
async fn directory_probe_photo(t: &OwaTransport, store: &Store, account: AccountId, first: &str) -> Result<()> {
    use aiowa_transport_owa::protocol;
    let domain = first.split_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
    let sql = format!(
        "SELECT lower(from_email) AS e, COUNT(*) AS n FROM items WHERE account_id = {} AND lower(from_email) LIKE '%@{}'
          GROUP BY e ORDER BY n DESC LIMIT 25",
        account.0,
        domain.replace('\'', "")
    );
    let mut emails = vec![first.to_string()];
    for e in store.debug_query(&sql)?.into_iter().skip(1).filter_map(|line| line.split('\t').next().map(String::from)) {
        if !emails.contains(&e) {
            emails.push(e);
        }
    }
    println!("Проба фото: адресов {} (первая запись поиска и частые отправители домена)", emails.len());
    let (mut with_photo, mut has_picture_true, mut with_manager, mut with_reports) = (0, 0, 0, 0);
    let mut sizes: Vec<usize> = Vec::new();
    let mut kinds: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut shapes: std::collections::BTreeSet<String> = Default::default();
    let mut photo_email: Option<String> = None;
    for e in &emails {
        let v = match t.resolve_names_value(e, true).await {
            Ok(v) => v,
            Err(err) => {
                println!("  ResolveNames: отказ {}", transport_error_code(&err));
                continue;
            }
        };
        let msgs = protocol::response_messages(&v);
        let msg = msgs.first().map(|m| (*m).clone()).unwrap_or_default();
        let res = protocol::resolutions_array(&msg).cloned().unwrap_or_default();
        let Some(r) = res.first() else { continue };
        let c = r.get("Contact").cloned().unwrap_or_default();
        if c.get("HasPicture").and_then(serde_json::Value::as_bool) == Some(true) {
            has_picture_true += 1;
        }
        if let Some(b) = protocol::parse_resolution_photo(r) {
            with_photo += 1;
            sizes.push(b.len());
            *kinds.entry(protocol::image_kind(&b).unwrap_or("неизвестен")).or_default() += 1;
            photo_email.get_or_insert_with(|| e.clone());
        }
        if c.get("Manager").and_then(serde_json::Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
            with_manager += 1;
        }
        if c.get("DirectReports").and_then(serde_json::Value::as_array).is_some_and(|a| !a.is_empty()) {
            with_reports += 1;
        }
        for key in ["HasPicture", "Photo", "ManagerMailbox", "DirectReports"] {
            if let Some(x) = c.get(key) {
                let shape = protocol::json_shape(x, 3);
                // Длины строк и массивов у каждой записи свои: форма — без чисел.
                let shape: String = shape.chars().filter(|ch| !ch.is_ascii_digit()).collect();
                shapes.insert(format!("{key}: {shape}"));
            }
        }
    }
    sizes.sort_unstable();
    println!(
        "  HasPicture true {has_picture_true}, Photo непустых {with_photo} (размеры {}, виды {kinds:?}), Manager {with_manager}, DirectReports {with_reports}",
        if sizes.is_empty() { "—".to_string() } else { format!("{}–{} байт", sizes[0], sizes[sizes.len() - 1]) }
    );
    for s in &shapes {
        println!("  форма {s}");
    }
    let target = photo_email.clone().unwrap_or_else(|| first.to_string());
    println!("GET фото: адрес {}", if photo_email.is_some() { "с фото в ResolveNames" } else { "без фото (с фото не нашлось)" });
    let nobody = format!("aiowa-no-such-person-probe@{domain}");
    /// Проба: имя, запрос и пары «ключ ответа → что искать».
    type Probe<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>);
    let probes: Vec<Probe> = vec![
        ("GetUserPhoto, HR48x48", "GetUserPhoto", vec![("email", target.as_str()), ("size", "HR48x48")]),
        ("GetUserPhoto, HR96x96", "GetUserPhoto", vec![("email", target.as_str()), ("size", "HR96x96")]),
        ("GetUserPhoto, HR240x240", "GetUserPhoto", vec![("email", target.as_str()), ("size", "HR240x240")]),
        ("GetUserPhoto, UA=0, HR96x96", "GetUserPhoto", vec![("email", target.as_str()), ("UA", "0"), ("size", "HR96x96")]),
        ("GetUserPhoto, без size", "GetUserPhoto", vec![("email", target.as_str())]),
        ("GetPersonaPhoto, HR96x96", "GetPersonaPhoto", vec![("email", target.as_str()), ("UA", "0"), ("size", "HR96x96")]),
        ("GetUserPhoto, нет такого адреса", "GetUserPhoto", vec![("email", nobody.as_str()), ("size", "HR96x96")]),
    ];
    for (label, op, params) in probes {
        let started = std::time::Instant::now();
        match t.service_get_probe(op, &params, 2 * 1024 * 1024).await {
            Ok(r) => {
                let redirect = r.location.as_deref().map(|l| {
                    let l = l.to_ascii_lowercase();
                    if l.contains("logon.aspx") {
                        "на вход"
                    } else if l.contains("errorfe") {
                        "на страницу ошибки"
                    } else {
                        "другой"
                    }
                });
                // Короткий текст отказа без адресов — в вывод (форма ошибки), иначе только длина.
                let text = String::from_utf8_lossy(&r.bytes);
                let excerpt = if protocol::image_kind(&r.bytes).is_none() && !r.bytes.is_empty() && r.bytes.len() <= 200 && !text.contains('@') {
                    format!(", текст «{}»", text.trim())
                } else {
                    String::new()
                };
                println!(
                    "GET {label}: {} мс, статус {}, тип {}, ETag {}, Cache-Control {}{}, тело {} байт, вид {}{excerpt}",
                    started.elapsed().as_millis(),
                    r.status,
                    r.content_type.as_deref().unwrap_or("нет"),
                    if r.etag { "есть" } else { "нет" },
                    r.cache_control.as_deref().unwrap_or("нет"),
                    redirect.map(|w| format!(", редирект {w}")).unwrap_or_default(),
                    r.bytes.len(),
                    protocol::image_kind(&r.bytes).unwrap_or(if r.bytes.is_empty() { "пусто" } else { "не картинка" })
                );
            }
            Err(e) => println!("GET {label}: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis()),
        }
    }
    Ok(())
}

/// Проба раздела «Организация» (`aiowa org --probe`): перечень адресных списков, листание списка
/// страницами, свойства записи и лестница размеров фото. Только чтение; в вывод идут счётчики,
/// длины, коды и размеры картинок — без имён, адресов и названий списков.
/// `aiowa org --pull`: загрузка людей организации и их фото шагами с паузами — тем же кодом, что
/// у фоновой очереди окна (`aiowa_sync::org`). База `org.db` и папка `org` — рядом с `--db`.
/// Печатаются только счётчики и размеры.
async fn org_pull(t: Arc<OwaTransport>, db_path: &std::path::Path, max_steps: usize, group: Option<i64>) -> Result<()> {
    use aiowa_store::OrgStore;
    use aiowa_sync::org::{choose_list, pause_after, OrgStep, OrgSync};
    use std::collections::BTreeMap;

    let store = Arc::new(OrgStore::open(OrgStore::path_beside(db_path))?);
    let sync = OrgSync::new(t, store.clone());
    let pick = |store: &OrgStore| -> Result<()> {
        let Some(group) = group else { return Ok(()) };
        match store.lists()?.into_iter().find(|l| l.priority == group) {
            Some(l) => {
                choose_list(store, &l.id).map_err(|e| anyhow!("{e}"))?;
            }
            None => println!("Списка с группой сортировки {group} нет: остаётся выбранный"),
        }
        Ok(())
    };
    pick(&store)?;
    let started = std::time::Instant::now();
    let (mut steps, mut paused) = (0usize, std::time::Duration::ZERO);
    loop {
        if steps >= max_steps {
            println!("Остановка: {max_steps} шагов за запуск, продолжение — следующим запуском");
            break;
        }
        let step_started = std::time::Instant::now();
        let step = sync.step(jiff::Timestamp::now().as_millisecond()).await.map_err(|e| anyhow!("шаг {}: {e}", steps + 1))?;
        let worked = step_started.elapsed();
        steps += 1;
        match &step {
            OrgStep::Lists { lists } => {
                println!("Шаг {steps}: адресных списков {lists} за {} мс", worked.as_millis());
                pick(&store)?;
            }
            OrgStep::People { taken, loaded, total, finished, left } => println!("Шаг {steps}: страница списка — записей {taken}, в базе {loaded}, всего по словам сервера {total:?}, конец прохода {finished}, выбыло {left}; {} мс", worked.as_millis()),
            OrgStep::Photos { asked, stored, absent, failed } => println!("Шаг {steps}: фото — спрошено {asked}, записано {stored}, нет фото {absent}, без ответа {failed}; {} мс", worked.as_millis()),
            OrgStep::Totals { asked } => println!("Шаг {steps}: число записей спрошено у {asked} списков; {} мс", worked.as_millis()),
            OrgStep::Catalog { people, with_photo } => println!("Шаг {steps}: каталог записан — людей {people}, с фото {with_photo}"),
            OrgStep::Idle => {
                println!("Шаг {steps}: делать нечего");
                break;
            }
        }
        if step.used_server() {
            let pause = pause_after(worked).max(sync.load_pause());
            paused += pause;
            tokio::time::sleep(pause).await;
        }
    }
    println!("Итого шагов {steps} за {} с, из них пауз {} с", started.elapsed().as_secs(), paused.as_secs());

    let Some(list) = sync.current_list().map_err(|e| anyhow!("{e}"))? else {
        println!("Список не выбран");
        return Ok(());
    };
    let totals: Vec<String> = store.lists()?.iter().map(|l| format!("{}: {}", l.priority, l.total.map(|t| t.to_string()).unwrap_or_else(|| "?".into()))).collect();
    println!("Записей по спискам (группа: число): {}", totals.join(", "));
    let counts = store.counts(&list.id)?;
    println!("Список: группа {}, имя {} зн.; людей {}, с фото {}, без фото {}, фото не спрошено {}", list.priority, list.name.chars().count(), counts.people, counts.with_photo, counts.no_photo, counts.pending);
    let people = store.people(&list.id, "", false, 0, 1_000_000)?;
    let filled = |f: fn(&aiowa_store::OrgPerson) -> bool| people.iter().filter(|p| f(p)).count();
    println!(
        "Поля: имя {}, должность {}, отдел {}, компания {}, офис {}, рабочий тел. {}, мобильный {}; уменьшенных копий {}",
        filled(|p| p.name.is_some()),
        filled(|p| p.title.is_some()),
        filled(|p| p.department.is_some()),
        filled(|p| p.company.is_some()),
        filled(|p| p.office.is_some()),
        filled(|p| p.business_phone.is_some()),
        filled(|p| p.mobile_phone.is_some()),
        filled(|p| p.has_thumb),
    );
    let mut sizes: BTreeMap<(i64, i64), (usize, i64)> = BTreeMap::new();
    for p in people.iter().filter(|p| p.photo == aiowa_store::PhotoState::Present) {
        let e = sizes.entry((p.photo_width.unwrap_or(0), p.photo_height.unwrap_or(0))).or_default();
        e.0 += 1;
        e.1 += p.photo_bytes.unwrap_or(0);
    }
    let sizes: Vec<String> = sizes.iter().rev().map(|((w, h), (n, bytes))| format!("{w}×{h} — {n} шт., {} КБ", bytes / 1024)).collect();
    println!("Размеры фото: {}", if sizes.is_empty() { "нет".into() } else { sizes.join("; ") });
    let files = std::fs::read_dir(store.photos_dir()).map(|d| d.count()).unwrap_or(0);
    let catalog = std::fs::metadata(store.catalog_path()).map(|m| m.len()).ok();
    println!("Файлов фото в папке {files}; catalog.json: {}", catalog.map(|n| format!("{n} байт")).unwrap_or_else(|| "нет".into()));
    Ok(())
}

async fn org_probe(t: &OwaTransport, photo_people: usize, count_lists: bool) -> Result<()> {
    use aiowa_transport::AddressList;
    use aiowa_transport_owa::protocol;
    use std::collections::{BTreeMap, BTreeSet};
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(250));

    let started = std::time::Instant::now();
    let v = match t.people_filters_value().await {
        Ok(v) => v,
        Err(e) => {
            println!("GetPeopleFilters: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis());
            return Ok(());
        }
    };
    let filters = v.as_array().cloned().unwrap_or_default();
    let mut types: BTreeMap<String, usize> = BTreeMap::new();
    for f in &filters {
        *types.entry(f.pointer("/FolderId/__type").and_then(serde_json::Value::as_str).unwrap_or("?").to_string()).or_default() += 1;
    }
    println!("GetPeopleFilters: {} мс, массив {}, фильтров {}, виды {types:?}", started.elapsed().as_millis(), v.is_array(), filters.len());
    if !v.is_array() {
        println!("  форма ответа: {}", protocol::json_shape(&v, 3));
    }
    let lists = protocol::parse_people_filters(&v);
    let mut by_priority: BTreeMap<i64, usize> = BTreeMap::new();
    for l in &lists {
        *by_priority.entry(l.priority).or_default() += 1;
    }
    let counts: Vec<i64> = filters.iter().filter_map(|f| f.get("TotalCount").and_then(serde_json::Value::as_i64)).collect();
    println!("  адресных списков {}, по группам сортировки {by_priority:?}, TotalCount больше нуля у {}", lists.len(), counts.iter().filter(|n| **n > 0).count());
    let Some(list) = lists.iter().find(|l| l.priority == AddressList::ALL_USERS).or_else(|| lists.iter().find(|l| l.priority == AddressList::GLOBAL)).or(lists.first()) else {
        println!("Адресных списков нет: листать нечего");
        return Ok(());
    };
    println!("Список для пробы: группа {}, имя {} зн., идентификатор {} зн.", list.priority, list.name.chars().count(), list.id.len());

    // Листание: страницы, сортировка, предел размера страницы.
    let emails = |v: &serde_json::Value| -> Vec<String> { protocol::find_people_array(v).map(|a| a.iter().filter_map(protocol::parse_persona).filter_map(|p| p.email_key()).collect()).unwrap_or_default() };
    type Page<'a> = (&'a str, usize, usize, &'a [&'a str], bool);
    let more: &[&str] = &["persona:Title", "persona:OfficeLocations", "persona:BusinessPhoneNumbers", "persona:MobilePhones", "persona:Departments", "persona:CompanyNames"];
    let pages: Vec<Page> = vec![
        ("смещение 0, по 100", 0, 100, protocol::PERSONA_EXTRA_FIELDS, false),
        ("смещение 100, по 100", 100, 100, protocol::PERSONA_EXTRA_FIELDS, false),
        ("с сортировкой по имени, смещение 0, по 100", 0, 100, protocol::PERSONA_EXTRA_FIELDS, true),
        ("форма Default, смещение 0, по 100", 0, 100, &[], false),
        ("с отделом и компанией, смещение 0, по 100", 0, 100, more, false),
        ("смещение 0, по 500", 0, 500, protocol::PERSONA_EXTRA_FIELDS, false),
        ("смещение за концом списка, по 100", 100_000, 100, protocol::PERSONA_EXTRA_FIELDS, false),
    ];
    let mut first: Vec<DirectoryPerson> = Vec::new();
    let mut first_emails: Vec<String> = Vec::new();
    let mut base_keys: BTreeSet<String> = BTreeSet::new();
    let mut list_total: Option<usize> = None;
    for (i, (label, offset, max, fields, sorted)) in pages.into_iter().enumerate() {
        pause().await;
        let started = std::time::Instant::now();
        let v = match t.address_list_value(&list.id, offset, max, fields, sorted).await {
            Ok(v) => v,
            Err(e) => {
                println!("FindPeople ({label}): отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis());
                continue;
            }
        };
        let ms = started.elapsed().as_millis();
        if let Some((code, _)) = protocol::body_error(&v) {
            println!("FindPeople ({label}): отказ в ответе {code} за {ms} мс");
            continue;
        }
        let arr = protocol::find_people_array(&v).cloned().unwrap_or_default();
        let people: Vec<DirectoryPerson> = arr.iter().filter_map(protocol::parse_persona).collect();
        let got = emails(&v);
        let body = v.get("Body").cloned().unwrap_or_default();
        println!(
            "FindPeople ({label}): {ms} мс, записей в ответе {}, всего в списке {:?}, первая строка {:?}, {}",
            arr.len(),
            body.get("TotalNumberOfPeopleInView").and_then(serde_json::Value::as_i64),
            body.get("FirstLoadedRowIndex").and_then(serde_json::Value::as_i64),
            describe_people(&people)
        );
        match i {
            0 => {
                base_keys = protocol::key_union(&arr).into_iter().map(|(k, _)| k).collect();
                println!("  ключи записи: {}", base_keys.iter().cloned().collect::<Vec<_>>().join(", "));
                // Порядок сервера: по имени ли он (сравнение строк в нижнем регистре).
                let names: Vec<String> = people.iter().filter_map(|p| p.display_name.as_deref()).map(str::to_lowercase).collect();
                println!("  имена идут по возрастанию: {} пар из {}", names.windows(2).filter(|w| w[0] <= w[1]).count(), names.len().saturating_sub(1));
                list_total = protocol::people_total(&v);
                first = people;
                first_emails = got;
            }
            1 => println!("  совпало адресов с первой страницей: {} из {}", got.iter().filter(|e| first_emails.contains(e)).count(), got.len()),
            2 => println!("  порядок как без сортировки: {} первых адресов из {}", got.iter().zip(&first_emails).take_while(|(a, b)| a == b).count(), got.len().min(first_emails.len())),
            3 => println!("  адреса те же, что с дополнительными свойствами: {} из {}", got.iter().zip(&first_emails).take_while(|(a, b)| a == b).count(), first_emails.len()),
            4 => {
                let added: Vec<String> = protocol::key_union(&arr)
                    .into_iter()
                    .filter(|(k, _)| !base_keys.contains(k))
                    .map(|(k, n)| format!("{k}×{n} (непусто {})", arr.iter().filter(|p| p.get(&k).is_some_and(|x| !x.is_null() && x != "" && x.as_array().is_none_or(|a| !a.is_empty()))).count()))
                    .collect();
                println!("  новые ключи: [{}]", added.join(", "));
            }
            5 => println!("  первые адреса те же, что у страницы по 100: {} из {}", got.iter().zip(&first_emails).take_while(|(a, b)| a == b).count(), first_emails.len()),
            _ => {}
        }
    }
    println!("Всего в списке по словам сервера: {list_total:?}");

    // Сколько людей в каждом списке: по одной записи со списка.
    if count_lists {
        let mut totals: Vec<(i64, usize)> = Vec::new();
        let mut unknown = 0;
        for l in &lists {
            pause().await;
            match t.address_list_value(&l.id, 0, 1, &[], false).await {
                Ok(v) => match protocol::people_total(&v) {
                    Some(n) => totals.push((l.priority, n)),
                    None => unknown += 1,
                },
                Err(e) => {
                    println!("  список группы {}: отказ {}", l.priority, transport_error_code(&e));
                    unknown += 1;
                }
            }
        }
        totals.sort_unstable();
        println!("Записей по спискам (группа, число): {totals:?}; число не названо у {unknown}");
    }

    // Фото: кто из первой страницы с фото и какой размер сервер отдаёт на самом деле.
    let candidates: Vec<String> = first.iter().filter(|p| p.kind == PersonKind::Mailbox).filter_map(|p| p.email_key()).take(40).collect();
    let big = protocol::photo_size(aiowa_transport::PHOTO_SIDES[0]);
    let mut with_photo: Vec<String> = Vec::new();
    let mut without: Option<String> = None;
    let (mut asked, mut statuses): (usize, BTreeMap<u16, usize>) = (0, BTreeMap::new());
    for e in &candidates {
        if with_photo.len() >= photo_people {
            break;
        }
        pause().await;
        asked += 1;
        match t.service_get_probe("GetUserPhoto", &[("email", e.as_str()), ("size", big.as_str())], 4 * 1024 * 1024).await {
            Ok(r) => {
                *statuses.entry(r.status).or_default() += 1;
                if protocol::image_kind(&r.bytes).is_some_and(|k| k != "gif") {
                    with_photo.push(e.clone());
                } else if without.is_none() {
                    without = Some(e.clone());
                }
            }
            Err(err) => println!("GET фото {big}: отказ {}", transport_error_code(&err)),
        }
    }
    println!("Фото {big}: спрошено {asked} человек, ответы по кодам {statuses:?}, с фото {}", with_photo.len());
    for (n, e) in with_photo.iter().enumerate() {
        let mut line: Vec<String> = Vec::new();
        for side in aiowa_transport::PHOTO_SIDES {
            pause().await;
            let size = protocol::photo_size(side);
            line.push(match t.service_get_probe("GetUserPhoto", &[("email", e.as_str()), ("size", size.as_str())], 4 * 1024 * 1024).await {
                Ok(r) => match protocol::image_size(&r.bytes) {
                    Some((w, h)) => format!("{side} → {w}×{h}, {} байт, {}", r.bytes.len(), protocol::image_kind(&r.bytes).unwrap_or("?")),
                    None => format!("{side} → код {}, {} байт", r.status, r.bytes.len()),
                },
                Err(err) => format!("{side} → отказ {}", transport_error_code(&err)),
            });
        }
        println!("  человек {}: {}", n + 1, line.join("; "));
    }
    if let Some(e) = without {
        let mut line: Vec<String> = Vec::new();
        for side in [96u32, 48] {
            pause().await;
            let size = protocol::photo_size(side);
            line.push(match t.service_get_probe("GetUserPhoto", &[("email", e.as_str()), ("size", size.as_str())], 4 * 1024 * 1024).await {
                Ok(r) => format!("{side} → код {}, {} байт, {}", r.status, r.bytes.len(), protocol::image_kind(&r.bytes).unwrap_or("не картинка")),
                Err(err) => format!("{side} → отказ {}", transport_error_code(&err)),
            });
        }
        println!("  человек без фото в {big}: {}", line.join("; "));
    }
    Ok(())
}

/// Один `FindPeople` с `AdditionalProperties` `fields`: принят ли, какие ключи добавились к
/// базовым `base_keys` и их форма (без значений).
async fn probe_persona_fields(t: &OwaTransport, query: &str, base_keys: &std::collections::BTreeSet<String>, fields: &[&str], label: &str) -> bool {
    use aiowa_transport_owa::protocol;
    let started = std::time::Instant::now();
    let v = match t.call("FindPeople", protocol::V_2017, protocol::find_people_body_with(query, 5, fields)).await {
        Ok(v) => v,
        Err(e) => {
            println!("  {label}: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis());
            return false;
        }
    };
    let ms = started.elapsed().as_millis();
    if let Some((code, _)) = protocol::body_error(&v) {
        println!("  {label}: отказ в ответе {code} за {ms} мс");
        return false;
    }
    let arr = protocol::find_people_array(&v).cloned().unwrap_or_default();
    let new_keys: Vec<(String, usize)> = protocol::key_union(&arr).into_iter().filter(|(k, _)| !base_keys.contains(k)).collect();
    let listed: Vec<String> = new_keys
        .iter()
        .map(|(k, n)| format!("{k}×{n} (непусто {})", arr.iter().filter(|p| p.get(k).is_some_and(|x| !x.is_null() && x != "" && x.as_array().is_none_or(|a| !a.is_empty()))).count()))
        .collect();
    println!("  {label}: принято, {ms} мс, записей {}, новые ключи [{}]", arr.len(), listed.join(", "));
    for (k, _) in &new_keys {
        if let Some(x) = arr.iter().find_map(|p| p.get(k).filter(|x| !x.is_null())) {
            println!("    форма {k}: {}", protocol::json_shape(x, 3));
        }
    }
    true
}

/// Параметры `aiowa directory`.
struct DirectoryOpts<'a> {
    query: &'a str,
    resolve: bool,
    expand: Option<&'a str>,
    prefix3: bool,
    max: usize,
    probe_shapes: bool,
    probe_photo: bool,
    dl_candidates: usize,
    dl_queries: &'a [String],
}

/// Живая проверка справочника одной сессией (`aiowa directory`): только чтение.
async fn directory_flow(t: &OwaTransport, store: &Store, account: AccountId, opts: &DirectoryOpts<'_>) -> Result<()> {
    use aiowa_transport_owa::protocol;
    let DirectoryOpts { query, resolve, expand, prefix3, max, .. } = *opts;
    let mut found = directory_find(t, store, account, "запрос", query, max).await;
    let short: String = query.chars().take(3).collect();
    if prefix3 && short.chars().count() == 3 {
        found.extend(directory_find(t, store, account, "три буквы", &short, max).await);
    }
    for (i, q) in opts.dl_queries.iter().enumerate() {
        let people = match t.find_people(q, max).await {
            Ok(p) => p,
            Err(e) => {
                println!("FindPeople (поиск списков, запрос {}): отказ {}", i + 1, transport_error_code(&e));
                continue;
            }
        };
        println!("FindPeople (поиск списков, запрос {}, {} символов): {}", i + 1, q.chars().count(), describe_people(&people));
        found.extend(people);
    }
    if opts.probe_shapes {
        directory_probe_shapes(t, if short.chars().count() == 3 { &short } else { query }).await;
    }
    if resolve {
        found.extend(directory_resolve(t, store, account, "запрос", query, true).await);
        directory_resolve(t, store, account, "запрос", query, false).await;
        if prefix3 && short.chars().count() == 3 {
            found.extend(directory_resolve(t, store, account, "три буквы", &short, true).await);
        }
        // Как карточка контакта: ResolveNames по адресу первой найденной записи ящика.
        if let Some(email) = found.iter().find(|p| p.kind == PersonKind::Mailbox).and_then(|p| p.email_key()) {
            let started = std::time::Instant::now();
            match t.resolve_names(&email, true).await {
                Ok(people) => println!("ResolveNames по адресу первой записи (трейт): {} мс, {}", started.elapsed().as_millis(), describe_people(&people)),
                Err(e) => println!("ResolveNames по адресу первой записи (трейт): отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis()),
            }
            match store.contact_local_stats(account, &email) {
                Ok(s) => println!("Переписка с этим адресом по локальной базе: писем от него {}, ему {}, последнее {}", s.messages_from, s.messages_to, if s.last_ms.is_some() { "есть" } else { "нет" }),
                Err(e) => println!("Переписка по локальной базе: ошибка {e}"),
            }
        }
    }
    if opts.probe_photo {
        match found.iter().find(|p| p.kind == PersonKind::Mailbox).and_then(|p| p.email_key()) {
            Some(email) => directory_probe_photo(t, store, account, &email).await?,
            None => println!("Проба фото: в результатах нет записи ящика с SMTP-адресом, пропущено"),
        }
    }
    if let Some(target) = expand {
        let email = if target.eq_ignore_ascii_case("first") {
            match found.iter().find(|p| p.kind.is_list()).and_then(|p| p.email_key()) {
                Some(e) => {
                    println!("ExpandDL: первый список рассылки из результатов");
                    Some(e)
                }
                None => {
                    println!("ExpandDL: списков рассылки с SMTP-адресом в результатах нет; кандидаты из локальной базы (частые получатели, которые сами не писали)");
                    let mut chosen = None;
                    for (i, cand) in dl_candidates(store, account, opts.dl_candidates)?.iter().enumerate() {
                        let started = std::time::Instant::now();
                        match t.resolve_names(cand, false).await {
                            Ok(people) => {
                                let kinds: Vec<&str> = people.iter().map(|p| p.kind.key()).collect();
                                println!("  кандидат {}: ResolveNames {} мс, записей {}, виды [{}]", i + 1, started.elapsed().as_millis(), people.len(), kinds.join(", "));
                                if people.len() == 1 && people[0].kind.is_list() {
                                    chosen = people[0].email_key();
                                    break;
                                }
                            }
                            Err(e) => println!("  кандидат {}: отказ {} за {} мс", i + 1, transport_error_code(&e), started.elapsed().as_millis()),
                        }
                    }
                    if chosen.is_none() {
                        println!("ExpandDL: список рассылки не найден, пропущено");
                    }
                    chosen
                }
            }
        } else {
            Some(target.to_string())
        };
        if let Some(email) = email {
            let started = std::time::Instant::now();
            match t.expand_dl_value(&email).await {
                Ok(v) => {
                    let ms = started.elapsed().as_millis();
                    let msgs = protocol::response_messages(&v);
                    let msg = msgs.first().map(|m| (*m).clone()).unwrap_or_default();
                    println!(
                        "ExpandDL: {ms} мс, ответ {} байт; сообщение {} {} {}",
                        v.to_string().len(),
                        protocol::str_of(&msg, "__type").unwrap_or("без __type"),
                        protocol::str_of(&msg, "ResponseClass").unwrap_or("?"),
                        protocol::str_of(&msg, "ResponseCode").unwrap_or("?")
                    );
                    println!("  ключи сообщения: [{}]", msg.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default());
                    if let Some(dl) = msg.get("DLExpansion") {
                        println!("  DLExpansion: {} [{}]", if dl.is_array() { "массив" } else { "объект" }, scalar_fields(dl));
                    }
                    let members = protocol::dl_expansion_array(&msg).cloned().unwrap_or_default();
                    println!("  участники: {}; ключи: {}", members.len(), keys_line(&members));
                    match OwaTransport::expand_dl_result(&v) {
                        Ok(people) => {
                            println!("  разобрано: {}", describe_people(&people));
                            if let Ok(n) = store.upsert_directory_people(account, &people) {
                                println!("  в кэш справочника записано {n}");
                            }
                        }
                        Err(e) => println!("  разбор: отказ {}", transport_error_code(&e)),
                    }
                }
                Err(e) => println!("ExpandDL: отказ {} за {} мс", transport_error_code(&e), started.elapsed().as_millis()),
            }
        }
    }
    for (label, q) in [("запрос", query.to_string()), ("три буквы", short.clone())] {
        if label == "три буквы" && !prefix3 {
            continue;
        }
        let started = std::time::Instant::now();
        let cached = store.directory_search_cached(account, &q, 50)?;
        println!("Кэш справочника ({label}): {} записей за {} мкс", cached.len(), started.elapsed().as_micros());
    }
    Ok(())
}

async fn connect(cli: &Cli) -> Result<OwaTransport> {
    let password = load_password(&cli.user)?;
    let creds = Credentials { host: cli.host.clone(), user: cli.user.clone(), password };
    let config = OwaConfig { time_zone: cli.tz.clone(), ..OwaConfig::default() };
    OwaTransport::connect(creds, config).await.map_err(|e| anyhow!("вход не удался: {e}"))
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,reqwest=warn,pdf_extract=error,lopdf=error"));
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).without_time().init();
}

fn folder_selection(spec: &str) -> FolderSelection {
    let names: Vec<String> = spec.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
    if names.is_empty() || (names.len() == 1 && names[0].eq_ignore_ascii_case("all")) { FolderSelection::AllMail } else { FolderSelection::Named(names) }
}

fn fmt_date(t: Option<jiff::Timestamp>) -> String {
    t.map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn main() -> Result<()> {
    // Будущее `real_main` в отладочной сборке огромно (все команды — одна функция): на куче и в
    // потоке с большим стеком, иначе главный поток (1 МиБ на Windows) переполняется ещё до
    // разбора аргументов: кадр опроса такого будущего растёт с каждой командой.
    let worker = std::thread::Builder::new()
        .name("aiowa-main".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(|| tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(Box::pin(real_main())))
        .context("не удалось запустить главный поток")?;
    worker.join().map_err(|_| anyhow!("главный поток завершился аварийно"))?
}

async fn real_main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    require_account(&cli)?;

    match &cli.cmd {
        Cmd::SetPassword => {
            let pw = rpassword::prompt_password(format!("Пароль для {} на {}: ", cli.user, cli.host)).context("не удалось прочитать пароль")?;
            if pw.is_empty() {
                bail!("пустой пароль не сохраняю");
            }
            keyring_entry(&cli.user)?.set_password(&pw).map_err(|e| anyhow!("keyring: {e}"))?;
            println!("Пароль сохранён (служба {KEYRING_SERVICE}, пользователь {}).", cli.user);
            return Ok(());
        }
        Cmd::ForgetPassword => {
            keyring_entry(&cli.user)?.delete_credential().map_err(|e| anyhow!("keyring: {e}"))?;
            println!("Пароль удалён.");
            return Ok(());
        }
        _ => {}
    }

    let db_path = cli.db.clone().unwrap_or_else(|| default_db_path(&cli.host, &cli.user));

    match &cli.cmd {
        Cmd::Login => {
            let t = connect(&cli).await?;
            let info = t.server_info();
            let started = std::time::Instant::now();
            let folders = t.sync_folder_hierarchy(None).await.map_err(|e| anyhow!("{e}"))?;
            println!("Сервер {} сборка {}; папок в иерархии {} (SyncState {} символов) за {} мс", info.host, info.build.as_deref().unwrap_or("?"), folders.changes.len(), folders.state.0.len(), started.elapsed().as_millis());
            t.logoff().await.ok();
        }
        Cmd::Folders => {
            let t = connect(&cli).await?;
            let changes = t.sync_folder_hierarchy(None).await.map_err(|e| anyhow!("{e}"))?;
            print_folder_tree(&changes.changes);
            t.logoff().await.ok();
        }
        Cmd::Sync { days, folders, no_bodies, no_attachments, max_attachment_mb, cache_mb, pages } => {
            let store = Arc::new(Store::open(&db_path)?);
            let account = store.account(&cli.host, &cli.user)?;
            let opts = SyncOptions {
                folders: folder_selection(folders),
                body_days: if *days == 0 { None } else { Some(*days) },
                fetch_bodies: !no_bodies,
                fetch_attachments: !no_bodies && !no_attachments,
                max_attachment_bytes: max_attachment_mb * 1024 * 1024,
                attachment_cache_bytes: cache_mb * 1024 * 1024,
                max_pages: *pages,
                ..SyncOptions::default()
            };
            let cancel = Arc::new(AtomicBool::new(false));
            {
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        eprintln!("\nОстанавливаюсь после текущей пачки...");
                        cancel.store(true, Ordering::Relaxed);
                    }
                });
            }
            let transport = connect(&cli).await?;
            let engine = Engine::new(Arc::new(transport.clone()), store.clone(), account, cancel);
            let result = engine.run(&opts).await;
            transport.logoff().await.ok();
            let report = result.map_err(|e| anyhow!("синхронизация прервана: {e}"))?;
            println!(
                "Готово за {:.1} с: папок в иерархии {}, синхронизировано {}, свежих писем первыми {} (исчезло до конца выгрузки {}), пачек {}, писем создано {} / обновлено {} / удалено {}, флагов {}, тел загружено {} (ошибок {}, исчезло на сервере {}), вложений скачано {} ({:.1} МБ, с текстом {}, ошибок {}), из кэша вытеснено {} файлов ({:.1} МБ).\nБаза: {}",
                report.elapsed.as_secs_f32(),
                report.folders_in_hierarchy,
                report.folders_synced,
                report.recent_items,
                report.recent_vanished,
                report.pages,
                report.items_created,
                report.items_updated,
                report.items_deleted,
                report.read_flags,
                report.bodies_fetched,
                report.bodies_failed,
                report.bodies_gone,
                report.attachments_fetched,
                report.attachments_bytes as f64 / 1e6,
                report.attachments_with_text,
                report.attachments_failed,
                report.cache_files_evicted,
                report.cache_bytes_evicted as f64 / 1e6,
                db_path.display()
            );
        }
        Cmd::List { folder, limit } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let f = store.resolve_folder(account, folder)?.ok_or_else(|| anyhow!("папка «{folder}» не найдена в локальной базе"))?;
            let started = std::time::Instant::now();
            let rows = store.list_conversations(account, f.folder_pk, *limit)?;
            println!("{}: {} бесед за {} мс\n", f.name, rows.len(), started.elapsed().as_millis());
            println!("{}  {}  {:>5} {:>6}  Тема", pad("Дата", 16), pad("Участники", 36), "Писем", "Непроч");
            for c in rows {
                let who = c.participants.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let marker = if c.unread_count > 0 { "●" } else { " " };
                let clip = if c.has_attachments { " 📎" } else { "" };
                let count = if c.total_count != c.item_count { format!("{}/{}", c.item_count, c.total_count) } else { c.item_count.to_string() };
                println!("{}  {}  {:>5} {:>5}{}  {}{}", pad(&fmt_date(c.last_received_at), 16), pad(&who, 36), count, c.unread_count, marker, truncate(&c.topic.as_deref().unwrap_or("(без темы)").split_whitespace().collect::<Vec<_>>().join(" "), 70), clip);
            }
        }
        Cmd::Search { query, limit, stats } => {
            let store = Store::open(&db_path)?;
            // Учётная запись базы, как её находит окно: логин в базе может быть записан иначе.
            let account = store.resolve_account(&cli.host, &cli.user)?;
            // Первый поиск строит кэш корреспондентов ящика; время самого поиска — на втором.
            let warm = std::time::Instant::now();
            store.people_index(account)?;
            let warm_ms = warm.elapsed().as_millis();
            let started = std::time::Instant::now();
            let outcome = store.search_understood(account, query, *limit)?;
            let ms = started.elapsed().as_millis();
            let u = &outcome.understood;
            if *stats {
                let kinds: Vec<&str> = u.chips.iter().map(|c| c.kind.code()).collect();
                println!(
                    "писем={} по_запросу={} мс={} кэш_людей_мс={} условия=[{}] слов={} форм={} непонятых={} ослаблен={} match_символов={}",
                    outcome.hits.len(),
                    outcome.strict,
                    ms,
                    warm_ms,
                    kinds.join(","),
                    u.query.terms.len(),
                    u.query.forms.values().map(Vec::len).sum::<usize>(),
                    u.unknown.len(),
                    outcome.relaxed_note.is_some(),
                    u.query.fts_match().map(|m| m.chars().count()).unwrap_or(0)
                );
                return Ok(());
            }
            println!("{} результатов за {} мс\n", outcome.hits.len(), ms);
            if !u.chips.is_empty() {
                println!("понято: {}", u.chips.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(" · "));
                println!("в операторах: {}\n", u.canonical);
            }
            if let Some(note) = &outcome.relaxed_note {
                println!("по запросу найдено {}, {note}\n", outcome.strict);
            }
            for h in outcome.hits {
                let from = h.from_name.or(h.from_email).unwrap_or_default();
                let snippet = h.snippet.replace('\n', " ");
                let snippet = match &h.attachment_name {
                    Some(name) => format!("📎 {name}: {snippet}"),
                    None => snippet,
                };
                println!("{}  {}  [{}]  #{}\n    {}\n    {}\n", fmt_date(h.received_at), pad(&from, 28), h.folder_name.unwrap_or_default(), h.item_pk, truncate(h.subject.as_deref().unwrap_or("(без темы)"), 90), snippet);
            }
        }
        Cmd::IndexPreviews { batch } => {
            let store = Store::open(&db_path)?;
            let pending = store.previews_pending()?;
            let started = std::time::Instant::now();
            let (mut total, mut longest) = (0usize, 0u128);
            loop {
                let t = std::time::Instant::now();
                let n = store.index_previews(*batch)?;
                longest = longest.max(t.elapsed().as_millis());
                if n == 0 {
                    break;
                }
                total += n;
            }
            println!("ждало писем: {pending}, обработано: {total} за {:.1} с, самая долгая пачка: {longest} мс", started.elapsed().as_secs_f32());
        }
        Cmd::FetchAttachments { item_pk, max_mb } => {
            let store = Arc::new(Store::open(&db_path)?);
            let account = store.account(&cli.host, &cli.user)?;
            let rows = store.attachments_of_item(*item_pk)?;
            if rows.is_empty() {
                bail!("у письма #{item_pk} нет вложений в базе (тело ещё не загружено?)");
            }
            let transport = connect(&cli).await?;
            let engine = Engine::new(Arc::new(transport.clone()), store.clone(), account, Arc::new(AtomicBool::new(false)));
            let max_bytes = max_mb * 1024 * 1024;
            for a in rows.iter().filter(|a| !a.is_inline) {
                store.reset_attachment(a.attachment_pk)?;
                let todo = AttachmentTodo { attachment_pk: a.attachment_pk, item_pk: a.item_pk, server_id: a.server_id.clone(), name: a.name.clone(), content_type: a.content_type.clone(), size: a.size };
                let started = std::time::Instant::now();
                match engine.fetch_one_attachment(&todo, max_bytes, aiowa_extract_limit()).await {
                    Ok(f) => {
                        let text = store.attachment_text(a.attachment_pk)?.unwrap_or_default();
                        println!(
                            "{}: {} байт за {} мс, текст {} символов (состояние {}), файл {}\n    {}",
                            a.name.as_deref().unwrap_or("?"),
                            f.bytes,
                            started.elapsed().as_millis(),
                            f.text_chars,
                            f.text_state,
                            f.path.display(),
                            truncate(&text.replace('\n', " "), 300)
                        );
                    }
                    Err(e) => println!("{}: ошибка: {e}", a.name.as_deref().unwrap_or("?")),
                }
            }
            transport.logoff().await.ok();
        }
        Cmd::Stats => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let s = store.stats(account)?;
            println!(
                "База {} : {:.1} МБ, писем {}, тел {}, бесед {}, вложений {} (скачано {}, с текстом {}, в кэше {:.1} МБ)\n",
                db_path.display(),
                s.db_bytes as f64 / 1e6,
                s.items,
                s.bodies,
                s.conversations,
                s.attachments,
                s.attachments_fetched,
                s.attachments_with_text,
                s.attachment_cache_bytes as f64 / 1e6
            );
            println!("{} {:>8} {:>8} {:>8}  {:<10} {:<10} Синхр.", pad("Папка", 34), "Сервер", "Локально", "Тел", "Старейшее", "Новейшее");
            for f in s.folders {
                let fmt = |t: Option<jiff::Timestamp>| t.map(|t| t.strftime("%Y-%m-%d").to_string()).unwrap_or_default();
                println!(
                    "{} {:>8} {:>8} {:>8}  {:<10} {:<10} {}",
                    pad(&format!("{}{}", f.display_name, f.distinguished.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()), 34),
                    f.server_total,
                    f.local_items,
                    f.local_bodies,
                    fmt(f.oldest),
                    fmt(f.newest),
                    if f.synced { "полностью" } else { "частично" }
                );
            }
        }
        Cmd::MarkRead { item_pk, read } => {
            let store = Store::open(&db_path)?;
            let r = store.item_ref(*item_pk)?.ok_or_else(|| anyhow!("письмо #{item_pk} не найдено в базе или удалено"))?;
            println!("#{item_pk}: папка {}, is_read {} → {}, ChangeKey {}", r.folder_pk, r.is_read, read, if r.id.change_key.is_some() { "есть" } else { "нет" });
            let t = connect(&cli).await?;
            let result = t.set_read(std::slice::from_ref(&r.id), *read).await;
            t.logoff().await.ok();
            let results = result.map_err(|e| anyhow!("UpdateItem: {e}"))?;
            match results.first() {
                Some(WriteResult::Ok { id }) => {
                    let convs = store.set_read_local(&[*item_pk], *read)?;
                    store.update_item_id(*item_pk, id)?;
                    println!("UpdateItem: Ok; ItemId в ответе {}, ChangeKey {}; локально is_read = {}, бесед затронуто {}", if id.id == r.id.id { "тот же" } else { "другой" }, describe_change_key(&r.id, id), read, convs.len());
                }
                Some(WriteResult::Failed { code, message, .. }) => println!("UpdateItem: Failed {code}: {message}"),
                None => println!("UpdateItem: пустой ответ"),
            }
        }
        Cmd::Flag { item_pk, flagged } => {
            let store = Store::open(&db_path)?;
            let r = store.item_ref(*item_pk)?.ok_or_else(|| anyhow!("письмо #{item_pk} не найдено в базе или удалено"))?;
            println!("#{item_pk}: папка {}, is_flagged {} → {}", r.folder_pk, r.is_flagged, flagged);
            let t = connect(&cli).await?;
            let result = t.set_flag(std::slice::from_ref(&r.id), *flagged).await;
            t.logoff().await.ok();
            let results = result.map_err(|e| anyhow!("UpdateItem: {e}"))?;
            match results.first() {
                Some(WriteResult::Ok { id }) => {
                    let convs = store.set_flag_local(&[*item_pk], *flagged)?;
                    store.update_item_id(*item_pk, id)?;
                    println!("UpdateItem: Ok; ChangeKey {}; локально флаг = {}, бесед затронуто {}", describe_change_key(&r.id, id), flagged, convs.len());
                }
                Some(WriteResult::Failed { code, message, .. }) => println!("UpdateItem: Failed {code}: {message}"),
                None => println!("UpdateItem: пустой ответ"),
            }
        }
        Cmd::Move { item_pk, to, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let r = store.item_ref(*item_pk)?.ok_or_else(|| anyhow!("письмо #{item_pk} не найдено в базе или удалено"))?;
            let target = store.resolve_folder(account, to)?.ok_or_else(|| anyhow!("папка «{to}» не найдена в локальной базе"))?;
            if target.folder_pk == r.folder_pk {
                bail!("письмо #{item_pk} уже лежит в папке «{}»", target.name);
            }
            println!("#{item_pk}: из папки {} в «{}» (folder_pk {}) операцией MoveItem", r.folder_pk, target.name, target.folder_pk);
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let to_ref = FolderRef::Id(FolderId { id: target.server_id.clone(), change_key: None });
            let t = connect(&cli).await?;
            let result = t.move_items(std::slice::from_ref(&r.id), &to_ref).await;
            t.logoff().await.ok();
            let results = result.map_err(|e| anyhow!("MoveItem: {e}"))?;
            match results.first() {
                Some(WriteResult::Ok { id }) => {
                    let new_id = (id.id != r.id.id || id.change_key != r.id.change_key).then_some(id);
                    store.move_local(*item_pk, target.folder_pk, new_id)?;
                    println!("MoveItem: Ok; новый ItemId в ответе {}; локально письмо в папке {}", if new_id.is_some() { "есть" } else { "нет (остался прежний)" }, target.folder_pk);
                }
                Some(WriteResult::Failed { code, message, .. }) => println!("MoveItem: Failed {code}: {message}"),
                None => println!("MoveItem: пустой ответ"),
            }
        }
        Cmd::Delete { item_pk, permanent, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let r = store.item_ref(*item_pk)?.ok_or_else(|| anyhow!("письмо #{item_pk} не найдено в базе или удалено"))?;
            let deleted_items = store.folder_by_distinguished(account, "deleteditems")?;
            let in_deleted = deleted_items.as_ref().map(|(pk, _)| *pk == r.folder_pk).unwrap_or(false);
            let mode = if *permanent { DeleteMode::Hard } else { DeleteMode::ToDeletedItems };
            if in_deleted && !permanent {
                bail!("письмо #{item_pk} уже в «Удалённых»: используйте --permanent для удаления навсегда");
            }
            println!("#{item_pk}: папка {}, DeleteItem {}", r.folder_pk, if *permanent { "HardDelete (навсегда)" } else { "MoveToDeletedItems (в «Удалённые»)" });
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let result = t.delete_items(std::slice::from_ref(&r.id), mode).await;
            t.logoff().await.ok();
            let results = result.map_err(|e| anyhow!("DeleteItem: {e}"))?;
            match results.first() {
                Some(WriteResult::Ok { id }) => {
                    let new_id = (id.id != r.id.id).then_some(id);
                    match (mode, deleted_items) {
                        (DeleteMode::Hard, _) | (DeleteMode::ToDeletedItems, None) => {
                            let convs = store.mark_deleted_local(&[*item_pk])?;
                            println!("DeleteItem: Ok; локально deleted = 1, бесед затронуто {}", convs.len());
                        }
                        (DeleteMode::ToDeletedItems, Some((trash_pk, _))) => {
                            store.move_local(*item_pk, trash_pk, new_id)?;
                            println!("DeleteItem: Ok; новый ItemId в ответе {}; локально письмо в «Удалённых» (folder_pk {trash_pk})", if new_id.is_some() { "есть" } else { "нет" });
                        }
                    }
                }
                Some(WriteResult::Failed { code, message, .. }) => println!("DeleteItem: Failed {code}: {message}"),
                None => println!("DeleteItem: пустой ответ"),
            }
        }
        Cmd::FolderCreate { name, parent, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let name = aiowa_core::validate_folder_name(name).map_err(|e| anyhow!(e))?;
            let (parent_ref, parent_server_id, parent_label) = resolve_parent(&store, account, parent.as_deref())?;
            if let Some(existing) = store.resolve_folder(account, &name)? {
                println!("Внимание: папка с именем «{}» уже есть в базе (folder_pk {}); сервер откажет, если она в том же родителе.", existing.name, existing.folder_pk);
            }
            println!("Создать папку «{name}» в {parent_label} операцией CreateFolder (класс IPF.Note)");
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let started = std::time::Instant::now();
            let result = t.create_folder(&parent_ref, &name).await;
            // Локальная правка и иерархия — без `?` до logoff: ошибка базы не должна оставлять сессию.
            let outcome = match &result {
                Ok(id) => Some(
                    async {
                        let pk = store.insert_folder(account, &new_mail_folder(id, parent_server_id.as_deref(), &name))?;
                        let changes = refresh_hierarchy(&t, &store, account).await?;
                        Ok::<_, anyhow::Error>((pk, changes))
                    }
                    .await,
                ),
                Err(_) => None,
            };
            t.logoff().await.ok();
            let id = result.map_err(|e| anyhow!("CreateFolder: {e}"))?;
            let (pk, changes) = outcome.expect("при успехе заполнено")?;
            println!(
                "CreateFolder: Ok за {} мс; {}; локально folder_pk {pk}; SyncFolderHierarchy: изменений {}, папка {}",
                started.elapsed().as_millis(),
                describe_folder_id(&id),
                changes.len(),
                hierarchy_mention(&changes, &id.id).map(|(k, _)| k).unwrap_or("не упомянута")
            );
        }
        Cmd::FolderRename { folder_pk, name, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let f = store.folder_by_pk(account, *folder_pk)?.ok_or_else(|| anyhow!("папка #{folder_pk} не найдена в базе или удалена"))?;
            if let Some(d) = &f.distinguished {
                bail!("папка «{}» служебная ({d}): переименовывать нельзя", f.name);
            }
            let name = aiowa_core::validate_folder_name(name).map_err(|e| anyhow!(e))?;
            if name == f.name {
                bail!("папка #{folder_pk} уже называется «{name}»");
            }
            let id = store.folder_id_by_pk(account, *folder_pk)?.ok_or_else(|| anyhow!("папка #{folder_pk} не найдена"))?;
            println!("Переименовать папку #{folder_pk} «{}» → «{name}» операцией UpdateFolder (folder:DisplayName)", f.name);
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let started = std::time::Instant::now();
            let result = t.rename_folder(&id, &name).await;
            // Локальная правка и иерархия — без `?` до logoff: ошибка базы не должна оставлять сессию.
            let changes = match &result {
                Ok(new_id) => Some(
                    async {
                        store.rename_folder_local(*folder_pk, &name, Some(new_id))?;
                        refresh_hierarchy(&t, &store, account).await
                    }
                    .await,
                ),
                Err(_) => None,
            };
            t.logoff().await.ok();
            let new_id = result.map_err(|e| anyhow!("UpdateFolder: {e}"))?;
            let changes = changes.expect("при успехе заполнено")?;
            println!(
                "UpdateFolder: Ok за {} мс; в ответе {}, Id {}; локально имя «{name}»; SyncFolderHierarchy: изменений {}, папка {}",
                started.elapsed().as_millis(),
                describe_folder_id(&new_id),
                if new_id.id == id.id { "тот же" } else { "другой" },
                changes.len(),
                hierarchy_mention(&changes, &new_id.id).map(|(k, n)| format!("{k}{}", if n == Some(name.as_str()) { ", имя совпало" } else { "" })).unwrap_or_else(|| "не упомянута".into())
            );
        }
        Cmd::FolderDelete { folder_pk, permanent, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let f = store.folder_by_pk(account, *folder_pk)?.ok_or_else(|| anyhow!("папка #{folder_pk} не найдена в базе или удалена"))?;
            if let Some(d) = &f.distinguished {
                bail!("папка «{}» служебная ({d}): удалять нельзя", f.name);
            }
            let trash = store.folder_by_distinguished(account, "deleteditems")?;
            let in_trash = match &trash {
                Some((trash_pk, _)) => folder_is_under(&store, account, *folder_pk, *trash_pk)?,
                None => false,
            };
            if in_trash && !permanent {
                bail!("папка #{folder_pk} уже в «Удалённых»: используйте --permanent для удаления навсегда");
            }
            if !permanent && trash.is_none() {
                bail!("папка «Удалённые» не найдена в локальной базе: выполните синхронизацию или используйте --permanent");
            }
            let id = store.folder_id_by_pk(account, *folder_pk)?.ok_or_else(|| anyhow!("папка #{folder_pk} не найдена"))?;
            println!("Удалить папку #{folder_pk} «{}» ({} писем по счётчику) операцией DeleteFolder {}", f.name, f.total_count, if *permanent { "HardDelete (навсегда, с содержимым и подпапками)" } else { "MoveToDeletedItems (в «Удалённые»)" });
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let started = std::time::Instant::now();
            let result = t.delete_folder(&id, *permanent).await;
            // Локальная правка и иерархия — без `?` до logoff: ошибка базы не должна оставлять сессию.
            let outcome = match &result {
                Ok(()) => Some(
                    async {
                        let st = store.delete_folder_local(*folder_pk, if *permanent { None } else { trash.as_ref().map(|(pk, _)| *pk) })?;
                        let changes = refresh_hierarchy(&t, &store, account).await?;
                        Ok::<_, anyhow::Error>((st, changes))
                    }
                    .await,
                ),
                Err(_) => None,
            };
            t.logoff().await.ok();
            result.map_err(|e| anyhow!("DeleteFolder: {e}"))?;
            let (st, changes) = outcome.expect("при успехе заполнено")?;
            println!(
                "DeleteFolder: Ok за {} мс; локально папок {}, писем помечено {}; SyncFolderHierarchy: изменений {}, папка {}",
                started.elapsed().as_millis(),
                st.folders,
                st.items,
                changes.len(),
                hierarchy_mention(&changes, &id.id).map(|(k, _)| k).unwrap_or("не упомянута")
            );
        }
        Cmd::FolderCheck { probe_reply_to, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            println!("План одной сессией: CreateFolder «{FOLDER_CHECK_NAME}» в корне ящика → SyncFolderHierarchy → UpdateFolder «{FOLDER_CHECK_NAME_2}» → SyncFolderHierarchy → DeleteFolder HardDelete → SyncFolderHierarchy{}. Письма не трогаются.", probe_reply_to.map(|n| format!(" → GetItem ItemPart + message:ReplyTo по {n} письмам «Входящих» (только чтение)")).unwrap_or_default());
            if !yes_i_know {
                println!("Это запись в настоящий ящик (одна тестовая папка). Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let result = folder_check_flow(&t, &store, account).await;
            let probe = match probe_reply_to {
                Some(n) => Some(reply_to_probe(&t, &store, account, "inbox", *n).await),
                None => None,
            };
            t.logoff().await.ok();
            result?;
            if let Some(p) = probe {
                p?;
            }
        }
        Cmd::AttachmentListProbe { batches } => {
            let store = Store::open(&db_path)?;
            // Учётная запись базы, как её находит окно: логин в базе может быть записан иначе.
            let account = store.resolve_account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = attachment_list_probe(&t, &store, account, batches, &cli.host).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::AttachmentLists { limit, portion, no_pause } => {
            let store = Arc::new(Store::open(&db_path)?);
            let account = store.resolve_account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let engine = Engine::new(Arc::new(t.clone()), store.clone(), account, Arc::new(AtomicBool::new(false)));
            let result = attachment_lists_run(&engine, *limit, *portion, !*no_pause).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::ReplyToProbe { folder, limit } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = reply_to_probe(&t, &store, account, folder, *limit).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::RecentProbe { folders, limit } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = recent_probe(&t, &store, account, folders, *limit).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::Send { to, to_self, cc, subject, body, attach, yes_i_know, keep_draft } => {
            let mut recipients = split_addresses(to);
            if *to_self {
                let store = Store::open(&db_path)?;
                let account = store.account(&cli.host, &cli.user)?;
                let me = store.own_addresses(account)?.into_iter().next().ok_or_else(|| anyhow!("в локальной базе нет писем в «Отправленных»: собственный адрес неизвестен"))?;
                recipients.push(me);
            }
            let cc = split_addresses(cc);
            if recipients.is_empty() {
                bail!("нужен хотя бы один получатель: --to или --to-self");
            }
            if let Some(bad) = recipients.iter().chain(&cc).find(|a| !looks_like_email(a)) {
                bail!("адрес «{bad}» не похож на почтовый");
            }
            let files = load_attachments(attach)?;
            let msg = OutgoingMessage { to: participants(&recipients), cc: participants(&cc), bcc: vec![], subject: subject.clone(), body_html: text_to_html(body), importance: Importance::Normal };
            println!(
                "План: Кому {}{}, Копия {}, тема «{}», тело {} символов, вложений {} ({} байт)",
                recipients.len(),
                if *to_self { " (в том числе самому себе)" } else { "" },
                cc.len(),
                subject,
                body.chars().count(),
                files.len(),
                files.iter().map(|f| f.bytes.len()).sum::<usize>()
            );
            if !yes_i_know {
                println!("Письмо уйдёт из настоящего ящика. Повторите с --yes-i-know, чтобы отправить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let outcome = send_flow(&t, &msg, &files, *keep_draft).await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::DraftCheck { sync_drafts, yes_i_know } => {
            let store = Arc::new(Store::open(&db_path)?);
            let account = store.account(&cli.host, &cli.user)?;
            let owner = store.own_addresses(account)?.into_iter().next().ok_or_else(|| anyhow!("в локальной базе нет писем в «Отправленных»: собственный адрес неизвестен"))?;
            println!(
                "План одной сессией: CreateItem «{DRAFT_CHECK_SUBJECT}» без получателей → CreateAttachment «{DRAFT_CHECK_ATTACHMENT}» → GetItem → UpdateItem (тема «{DRAFT_CHECK_SUBJECT_2}», новое тело, Кому — свой адрес) → GetItem{} → DeleteAttachment → GetItem → DeleteItem HardDelete{}. Ничего не отправляется.",
                if *sync_drafts { " → Sync «Черновики» и сверка строки в базе" } else { "" },
                if *sync_drafts { " → Sync «Черновики» и сверка удаления" } else { "" }
            );
            if !yes_i_know {
                println!("Это запись в настоящий ящик (один тестовый черновик, удаляется навсегда). Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let result = draft_check_flow(&t, &store, account, &owner, *sync_drafts).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::ItemAttachmentCheck { send, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let owner = store.own_addresses(account)?.into_iter().next().ok_or_else(|| anyhow!("в локальной базе нет писем в «Отправленных»: собственный адрес неизвестен"))?;
            println!(
                "План одной сессией: CreateItem «{ITEM_ATT_SUBJECT}» → CreateAttachment ItemAttachment «{ITEM_ATT_INNER}» → GetItem → GetAttachment IncludeMimeContent → загрузка обычным путём → {}.",
                if *send { "SendItem на свой адрес" } else { "DeleteItem в «Удалённые»" }
            );
            if !yes_i_know {
                println!("Это запись в настоящий ящик. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let result = item_attachment_check(&t, &owner, *send).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::SendConflictCheck { big_kib, age_s, reply, compare, cleanup, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let owner = store.own_addresses(account)?.into_iter().next().ok_or_else(|| anyhow!("в локальной базе нет писем в «Отправленных»: собственный адрес неизвестен"))?;
            if *cleanup && *yes_i_know {
                let t = connect(&cli).await?;
                let result = send_conflict_cleanup(&t).await;
                t.logoff().await.ok();
                return result;
            }
            println!("План одной сессией: CreateItem «{SEND_CONFLICT_SUBJECT}» на свой адрес → UpdateItem → 3 CreateAttachment (большой {big_kib} КиБ) → SendItem сразу; отказы по конфликту повторяет сам транспорт.");
            if !yes_i_know {
                println!("Письмо уйдёт из настоящего ящика на свой же адрес. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let result = send_conflict_check(&t, &owner, *big_kib, *age_s, *reply, *compare).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::Signature => {
            let t = connect(&cli).await?;
            let result = t.user_signature().await;
            t.logoff().await.ok();
            match result.map_err(|e| anyhow!("GetUserConfiguration: {e}"))? {
                Some(sig) => {
                    println!("Подпись в OWA: {} символов HTML, тегов {}, добавлять автоматически: {}", sig.html.chars().count(), sig.html.matches('<').count(), if sig.auto_add { "да" } else { "нет" });
                    println!("{}", sig.html);
                }
                None => println!("Подпись в OWA не задана."),
            }
        }
        Cmd::Suggest { prefix, limit } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let started = std::time::Instant::now();
            let rows = store.suggest_recipients(account, prefix, *limit)?;
            println!("{} подсказок за {} мс", rows.len(), started.elapsed().as_millis());
            for r in rows {
                println!("{:>6}  {}  {}", r.weight, pad(r.name.as_deref().unwrap_or(""), 30), r.email);
            }
        }
        Cmd::Org { probe, probe_photos, probe_counts, pull, pull_steps, pull_group } => {
            if !*probe && !*pull {
                bail!("укажите --probe или --pull");
            }
            let t = Arc::new(connect(&cli).await?);
            let mut result = Ok(());
            if *probe {
                result = org_probe(&t, *probe_photos, *probe_counts).await;
            }
            if result.is_ok() && *pull {
                result = org_pull(t.clone(), &db_path, *pull_steps, *pull_group).await;
            }
            t.logoff().await.ok();
            result?;
        }
        Cmd::Directory { query, resolve, expand, prefix3, max, probe_shapes, probe_photo, dl_candidates, dl_query } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let query = match query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                Some(q) => {
                    println!("Запрос из аргумента: {} символов", q.chars().count());
                    q.to_string()
                }
                None => {
                    let (word, how) = owner_surname(&store, account)?;
                    println!("Запрос: {how}");
                    word
                }
            };
            let t = connect(&cli).await?;
            let opts = DirectoryOpts { query: &query, resolve: *resolve, expand: expand.as_deref(), prefix3: *prefix3, max: *max, probe_shapes: *probe_shapes, probe_photo: *probe_photo, dl_candidates: *dl_candidates, dl_queries: dl_query };
            let result = directory_flow(&t, &store, account, &opts).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::Calendar { from, to, details, offline, probe } => {
            let start = local_midnight(from)?;
            let end = local_midnight(to)?;
            if end <= start {
                bail!("конец окна должен быть позже начала");
            }
            let (start_ms, end_ms) = (start.as_millisecond(), end.as_millisecond());
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            match store.calendar_range_age(account, start_ms, end_ms)? {
                Some(age) => println!("Окно {from} – {to} (UTC {start} – {end}): в кэше, загружено {} с назад", age / 1000),
                None => println!("Окно {from} – {to} (UTC {start} – {end}): в кэше не покрыто"),
            }
            if *offline {
                print_calendar_rows(&store.calendar_events(account, start_ms, end_ms)?);
                return Ok(());
            }
            let t = connect(&cli).await?;
            let started = std::time::Instant::now();
            let fetched = t.find_calendar_view(start, end).await;
            let outcome = Box::pin(async {
                let events = fetched.map_err(|e| anyhow!("FindItem CalendarView: {e}"))?;
                println!("FindItem CalendarView: {} событий за {} мс", events.len(), started.elapsed().as_millis());
                let stored = store.replace_calendar_range(account, start_ms, end_ms, &events)?;
                let rows = store.calendar_events(account, start_ms, end_ms)?;
                println!("Кэш: записано {stored}, в окне из базы {}, возраст окна {:?} с", rows.len(), store.calendar_range_age(account, start_ms, end_ms)?.map(|a| a / 1000));
                print_calendar_rows(&rows);
                if let Some(sel) = details {
                    let mut index = None;
                    for s in sel.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        index = match s {
                            "recurring" => rows.iter().position(|r| CalendarItemType::parse(&r.calendar_type).is_recurring()),
                            "meeting" => rows.iter().position(|r| r.is_meeting),
                            s => Some(s.parse::<usize>().with_context(|| format!("--details: ожидается номер, recurring или meeting, получено «{s}»"))?.wrapping_sub(1)),
                        };
                        if index.is_some() {
                            break;
                        }
                    }
                    let Some(index) = index else {
                        println!("GetItem: в окне нет события вида «{sel}», подробности не запрошены.");
                        return Ok(());
                    };
                    let n = index + 1;
                    let row = rows.get(index).ok_or_else(|| anyhow!("события №{n} нет в списке из {}", rows.len()))?;
                    let started = std::time::Instant::now();
                    let d = t.get_calendar_item(&row.id).await.map_err(|e| anyhow!("GetItem события: {e}"))?;
                    let body_len = d.body.as_ref().and_then(|b| b.full_body.as_ref()).map(|s| s.chars().count()).unwrap_or(0);
                    let mut by_response: std::collections::BTreeMap<&'static str, usize> = Default::default();
                    for a in &d.attendees {
                        *by_response.entry(a.response.as_str()).or_default() += 1;
                    }
                    println!(
                        "GetItem №{n}: Ok за {} мс; тело {} символов{}, тип {:?}, участников {} (обязательных {}, по ответам {:?}), напоминание {}, повторение: {}, место {}, ChangeKey {}",
                        started.elapsed().as_millis(),
                        body_len,
                        d.body.as_ref().map(|b| if b.is_truncated { " (усечено)" } else { "" }).unwrap_or(" (нет)"),
                        d.body.as_ref().map(|b| b.body_type),
                        d.attendees.len(),
                        d.attendees.iter().filter(|a| a.required).count(),
                        by_response,
                        d.reminder_minutes.map(|m| format!("за {m} мин")).unwrap_or_else(|| "нет".into()),
                        d.recurrence_text.as_deref().unwrap_or("нет"),
                        d.event.location.as_ref().map(|l| format!("есть ({} символов)", l.chars().count())).unwrap_or_else(|| "нет".into()),
                        describe_change_key(&row.id, &d.event.id)
                    );
                    store.store_calendar_details(row.calendar_pk, &d)?;
                    let (body, attendees, reminder, recurrence) = store.calendar_details(row.calendar_pk)?.ok_or_else(|| anyhow!("подробности не сохранились"))?;
                    println!("Кэш подробностей: тело {} символов, участников {}, напоминание {:?}, повторение {}", body.map(|b| b.chars().count()).unwrap_or(0), attendees.len(), reminder, if recurrence.is_some() { "есть" } else { "нет" });
                    if *probe {
                        let started = std::time::Instant::now();
                        let shape = t.probe_calendar_item_shape(&row.id).await.map_err(|e| anyhow!("GetItem AllProperties: {e}"))?;
                        println!("GetItem AllProperties за {} мс, форма элемента (без содержимого):\n{shape}", started.elapsed().as_millis());
                    }
                }
                Ok::<(), anyhow::Error>(())
            })
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::CalendarCreate { subject, start, end, all_day, location, reminder, free_busy, private, body, required, optional, yes_i_know } => {
            let (start_ts, end_ts) = if *all_day { (all_day_bound(start)?, all_day_bound(end)?) } else { (local_datetime(start)?, local_datetime(end)?) };
            if end_ts <= start_ts {
                bail!("конец должен быть позже начала");
            }
            if subject.trim().is_empty() {
                bail!("тема пуста");
            }
            if reminder.is_some_and(|m| m < 0) {
                bail!("напоминание не может быть отрицательным");
            }
            let item = NewCalendarItem {
                subject: subject.clone(),
                start: start_ts,
                end: end_ts,
                is_all_day: *all_day,
                location: location.clone(),
                body_html: body.as_deref().map(text_to_html),
                required: attendee_participants(required, "обязательные участники")?,
                optional: attendee_participants(optional, "необязательные участники")?,
                reminder_minutes: *reminder,
                free_busy: parse_free_busy(free_busy)?,
                sensitivity_private: *private,
            };
            let attendees = item.required.len() + item.optional.len();
            println!(
                "План: событие {} – {} (UTC {} – {}), весь день {}, тема {} символов, место {}, напоминание {}, занятость {}, частное {}, описание {} символов, участников {}",
                fmt_local(start_ts.as_millisecond()),
                fmt_local(end_ts.as_millisecond()),
                start_ts,
                end_ts,
                if *all_day { "да" } else { "нет" },
                subject.chars().count(),
                if location.as_deref().map(str::trim).is_some_and(|l| !l.is_empty()) { "есть" } else { "нет" },
                reminder.map(|m| format!("за {m} мин")).unwrap_or_else(|| "нет".into()),
                item.free_busy.as_str(),
                if *private { "да" } else { "нет" },
                body.as_ref().map(|b| b.chars().count()).unwrap_or(0),
                attendees
            );
            if attendees > 0 {
                println!("ВНИМАНИЕ: с участниками это встреча, сервер разошлёт им приглашения (SendToAllAndSaveCopy).");
            }
            if !yes_i_know {
                println!("Это запись в настоящий календарь. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let outcome = async {
                let zone = calendar_time_zone(&t, &store, account).await?;
                let started = std::time::Instant::now();
                let id = t.create_calendar_item(&item, zone.as_deref()).await.map_err(|e| anyhow!("CreateItem CalendarItem: {e}"))?;
                println!("CreateItem CalendarItem: Ok за {} мс; ItemId {} символов, ChangeKey {}", started.elapsed().as_millis(), id.id.len(), id.change_key.as_ref().map(|c| format!("{} символов", c.len())).unwrap_or_else(|| "нет".into()));
                refresh_and_show(&t, &store, account, start_ts, &id, true).await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::CalendarUpdate { calendar_pk, subject, start, end, location, clear_location, reminder, no_reminder, free_busy, send_updates, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let row = store.calendar_event(*calendar_pk)?.ok_or_else(|| anyhow!("события #{calendar_pk} нет в кэше календаря (сначала `calendar --from --to`)"))?;
            if location.is_some() && *clear_location {
                bail!("--location и --clear-location вместе не имеют смысла");
            }
            if reminder.is_some() && *no_reminder {
                bail!("--reminder и --no-reminder вместе не имеют смысла");
            }
            let parse_at = |s: &str| if row.is_all_day { all_day_bound(s) } else { local_datetime(s) };
            let mut changes = CalendarItemChanges::default();
            let mut fields: Vec<&str> = Vec::new();
            if let Some(s) = subject {
                if s.trim().is_empty() {
                    bail!("тема пуста");
                }
                changes.subject = Some(s.clone());
                fields.push("тема");
            }
            if let Some(s) = start {
                changes.start = Some(parse_at(s)?);
                fields.push("начало");
            }
            if let Some(s) = end {
                changes.end = Some(parse_at(s)?);
                fields.push("конец");
            }
            if row.is_all_day && (changes.start.is_some() || changes.end.is_some()) {
                // Признак рядом с границами: по нему транспорт шлёт местные полуночи дат.
                changes.is_all_day = Some(true);
            }
            if let Some(l) = location {
                changes.location = Some(Some(l.clone()));
                fields.push("место");
            } else if *clear_location {
                changes.location = Some(None);
                fields.push("место (снять)");
            }
            if let Some(m) = reminder {
                if *m < 0 {
                    bail!("напоминание не может быть отрицательным");
                }
                changes.reminder_minutes = Some(Some(*m));
                fields.push("напоминание");
            } else if *no_reminder {
                changes.reminder_minutes = Some(None);
                fields.push("напоминание (выключить)");
            }
            if let Some(fb) = free_busy {
                changes.free_busy = Some(parse_free_busy(fb)?);
                fields.push("занятость");
            }
            if changes.is_empty() {
                bail!("нечего менять: укажите хотя бы одно поле");
            }
            let new_start = changes.start.map(|t| t.as_millisecond()).unwrap_or(row.start_at);
            let new_end = changes.end.map(|t| t.as_millisecond()).unwrap_or(row.end_at);
            // У всё-день границы в разных кодировках (новые — полуночи UTC дат, из кэша — местные
            // полуночи пояса пользователя): `updated_span` сравнивает их по датам.
            let span = updated_span(row.is_all_day, new_start, new_end)?;
            println!("Сейчас: {}", describe_calendar_row(&store, &row)?);
            println!("План: UpdateItem полей [{}], станет {span}, рассылка участникам: {}", fields.join(", "), if *send_updates { "да (SendToAllAndSaveCopy)" } else { "нет (SendToNone)" });
            if row.is_meeting && !send_updates {
                println!("Это встреча с участниками: без --send-updates они не узнают об изменении.");
            }
            if !yes_i_know {
                println!("Это запись в настоящий календарь. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let outcome = async {
                let zone = calendar_time_zone(&t, &store, account).await?;
                let started = std::time::Instant::now();
                let updated = t.update_calendar_item(&row.id, &changes, *send_updates, zone.as_deref()).await.map_err(|e| anyhow!("UpdateItem CalendarItem: {e}"))?;
                println!("UpdateItem CalendarItem: Ok за {} мс; ItemId {}, ChangeKey {}", started.elapsed().as_millis(), if updated.id == row.id.id { "тот же" } else { "другой" }, describe_change_key(&row.id, &updated));
                let old_day = local_day_window(jiff::Timestamp::from_millisecond(row.start_at)?)?;
                let new_at = jiff::Timestamp::from_millisecond(new_start)?;
                if local_day_window(new_at)? != old_day {
                    // День сменился: старое окно перечитывается, чтобы событие ушло из него.
                    refresh_calendar_window(&t, &store, account, old_day.0, old_day.1).await?;
                }
                refresh_and_show(&t, &store, account, new_at, &updated, true).await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::CalendarDelete { calendar_pk, permanent, send_cancellations, yes_i_know } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let row = store.calendar_event(*calendar_pk)?.ok_or_else(|| anyhow!("события #{calendar_pk} нет в кэше календаря (сначала `calendar --from --to`)"))?;
            let mode = if *permanent { DeleteMode::Hard } else { DeleteMode::ToDeletedItems };
            println!("Сейчас: {}", describe_calendar_row(&store, &row)?);
            println!("План: DeleteItem {}, рассылка отмены участникам: {}", if *permanent { "HardDelete (навсегда)" } else { "MoveToDeletedItems (в «Удалённые»)" }, if *send_cancellations { "да (SendToAllAndSaveCopy)" } else { "нет (SendToNone)" });
            if row.is_meeting && row.my_response != "Organizer" {
                if *send_cancellations {
                    bail!("--send-cancellations у чужой встречи: сервер отправил бы организатору отказ (Decline), а не отмену. Удалите без флага или ответьте «Отклонить» из окна.");
                }
                println!("ВНИМАНИЕ: это чужая встреча (вы не организатор): удаление уберёт её только из вашего календаря, организатор не узнает (SendToNone).");
            }
            if !yes_i_know {
                println!("Это запись в настоящий календарь. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let t = connect(&cli).await?;
            let outcome = async {
                let started = std::time::Instant::now();
                t.delete_calendar_item_with(&row.id, mode, *send_cancellations).await.map_err(|e| anyhow!("DeleteItem события: {e}"))?;
                println!("DeleteItem: Ok за {} мс", started.elapsed().as_millis());
                store.remove_calendar_event(*calendar_pk)?;
                refresh_and_show(&t, &store, account, jiff::Timestamp::from_millisecond(row.start_at)?, &row.id, false).await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::CalendarCheck { date, all_day, probe, yes_i_know } => {
            let date: jiff::civil::Date = match date {
                Some(d) => d.trim().parse().with_context(|| format!("дата «{d}» не в формате YYYY-MM-DD"))?,
                None => jiff::Zoned::now().date().tomorrow().map_err(|e| anyhow!("{e}"))?,
            };
            println!(
                "План: пояс пользователя из OWA → {date} {} «{CALENDAR_CHECK_SUBJECT}» без участников, место, напоминание 15 мин, занятость Tentative → FindItem дня → {} и смена места → FindItem → снятие места → FindItem → HardDelete → FindItem. Записей на сервер: 4. Одна сессия, приглашения никому не уходят.",
                if *all_day { "весь день" } else { "09:00–09:30" },
                if *all_day { "смена темы" } else { "перенос на 10:00–10:45" }
            );
            if !yes_i_know {
                println!("Это запись в настоящий календарь. Повторите с --yes-i-know, чтобы выполнить.");
                return Ok(());
            }
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let outcome = Box::pin(calendar_check_flow(&t, &store, account, date, *all_day, *probe)).await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::MeetingInfo { item_pk, probe } => {
            let store = Store::open(&db_path)?;
            let mut targets: Vec<(i64, ItemId, Option<String>)> = Vec::new();
            for s in item_pk.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let pk: i64 = s.parse().with_context(|| format!("item_pk «{s}» не число"))?;
                let r = store.item_ref(pk)?.ok_or_else(|| anyhow!("письмо #{pk} не найдено в базе или удалено"))?;
                let class = store.message_head(pk)?.and_then(|h| h.item_class);
                targets.push((pk, r.id, class));
            }
            if targets.is_empty() {
                bail!("нужен хотя бы один item_pk");
            }
            let t = connect(&cli).await?;
            let outcome = async {
                for (pk, id, class) in &targets {
                    let started = std::time::Instant::now();
                    match t.get_meeting_request(id).await {
                        Ok(info) => {
                            let duration = match (info.start, info.end) {
                                (Some(s), Some(e)) => format!("{} мин", e.duration_since(s).as_mins()),
                                _ => "?".into(),
                            };
                            println!(
                                "#{pk}: класс в базе {}; GetItem за {} мс: вид {}, начало {}, конец {}, длительность {}, весь день {}, место {}, организатор {}, мой ответ {}, устарело {}, связанное событие {}, повторение {}, ответ отправителя {}",
                                class.as_deref().unwrap_or("(нет)"),
                                started.elapsed().as_millis(),
                                info.kind.key(),
                                info.start.map(|s| fmt_local(s.as_millisecond())).unwrap_or_else(|| "нет".into()),
                                info.end.map(|e| fmt_local(e.as_millisecond())).unwrap_or_else(|| "нет".into()),
                                duration,
                                if info.is_all_day { "да" } else { "нет" },
                                info.location.as_ref().map(|l| format!("есть ({} символов)", l.chars().count())).unwrap_or_else(|| "нет".into()),
                                match &info.organizer {
                                    Some(p) => format!("есть ({}{})", if p.name.is_some() { "имя" } else { "" }, if p.email.is_some() { "+адрес" } else { "" }),
                                    None => "нет".into(),
                                },
                                info.my_response.as_str(),
                                if info.is_out_of_date { "да" } else { "нет" },
                                info.associated_calendar_item.as_ref().map(|i| format!("есть (Id {} символов)", i.id.len())).unwrap_or_else(|| "нет".into()),
                                if info.recurrence_text.is_some() { "есть" } else { "нет" },
                                info.response_type_of_sender.map(|r| r.as_str()).unwrap_or("нет"),
                            );
                        }
                        Err(e) => println!("#{pk}: класс в базе {}; GetItem: {e}", class.as_deref().unwrap_or("(нет)")),
                    }
                    if *probe {
                        let started = std::time::Instant::now();
                        match t.probe_meeting_request_shape(id).await {
                            Ok(shape) => println!("#{pk}: GetItem AllProperties за {} мс, форма элемента (без содержимого):\n{shape}", started.elapsed().as_millis()),
                            Err(e) => println!("#{pk}: GetItem AllProperties: {e}"),
                        }
                    }
                }
                Ok::<(), anyhow::Error>(())
            }
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::Mailbox { probe, record } => mailbox_command(&cli, &db_path, *probe, *record).await?,
        Cmd::DbSummary => match db_summary_target(&cli) {
            SummaryTarget::All => {
                let root = aiowa_store::identity::data_root();
                let paths = aiowa_store::identity::scan_databases(&root);
                if paths.is_empty() {
                    println!("Баз под {} нет", root.display());
                }
                for path in &paths {
                    // Одна непрочитанная база не мешает показать остальные.
                    if let Err(e) = print_db_summary(path) {
                        println!("База {}: не читается: {e}", path.display());
                    }
                }
                for dir in aiowa_store::identity::scan_leftovers(&root) {
                    println!("Остаток удаления {}: {:.1} МБ, не удалено до конца", dir.display(), aiowa_store::identity::dir_bytes(&dir) as f64 / 1e6);
                }
            }
            SummaryTarget::One(path) => print_db_summary(&path)?,
        },
        Cmd::Storage => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = storage_probe(&t, &store, account).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::EmptyFolderCheck { yes_i_know } => {
            if !*yes_i_know {
                println!("План: CreateFolder «{EMPTY_CHECK_NAME}» в корне ящика, два черновика без адресатов, EmptyFolder MoveToDeletedItems, подпапка с черновиком, EmptyFolder SoftDelete с подпапками, DeleteFolder HardDelete. Запуск: --yes-i-know");
                return Ok(());
            }
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = empty_folder_check(&t, &store, account).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::MoveFolderCheck { yes_i_know } => {
            if !*yes_i_know {
                println!("План: CreateFolder «{MOVE_CHECK_NAME}» (черновик без адресатов, подпапка) и «{MOVE_CHECK_TARGET}» в корне ящика, MoveFolder в «цель» с синхронизацией иерархии, в корень, в собственную подпапку (ждём отказ), DeleteFolder MoveToDeletedItems, MoveFolder из «Удалённых» в корень, DeleteFolder HardDelete обеих. Запуск: --yes-i-know");
                return Ok(());
            }
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = move_folder_check(&t, &store, account).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::ContactCheck { yes_i_know } => {
            if !*yes_i_know {
                println!("План: CreatePersona «[AIOWA] Тест …» в «Контактах» (имя, адрес example.invalid, рабочий телефон), UpdatePersona {} полей по одному и замена телефона, GetItem после записи, FindPeople по папке, DeletePersonas. Запуск: --yes-i-know", PERSONA_PROBE_UPDATES.len());
                return Ok(());
            }
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let t = connect(&cli).await?;
            let result = contact_check(&t, &store, account).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::SkypeContacts { folders } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let mut list = Vec::new();
            for name in folders.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let f = store.resolve_folder(account, name)?.ok_or_else(|| anyhow!("папка «{name}» не найдена в локальной базе"))?;
                if f.distinguished.as_deref() != Some(name) {
                    bail!("«{name}» — не служебное имя папки");
                }
                list.push(f);
            }
            let t = connect(&cli).await?;
            let result = skype_contacts_probe(&t, &list).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::Presence { query, max, seconds } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let query = match query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                Some(q) => q.to_string(),
                None => owner_surname(&store, account)?.0,
            };
            let t = connect(&cli).await?;
            let result = presence_probe(&t, &query, *max, *seconds).await;
            t.logoff().await.ok();
            result?;
        }
        Cmd::Notify { seconds, folders, rows_only } => {
            let store = Store::open(&db_path)?;
            let account = store.account(&cli.host, &cli.user)?;
            let mut targets: Vec<(FolderId, String)> = Vec::new();
            for name in folders.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let f = store.resolve_folder(account, name)?.ok_or_else(|| anyhow!("папка «{name}» не найдена в локальной базе"))?;
                if !targets.iter().any(|(id, _)| id.id == f.server_id) {
                    targets.push((FolderId { id: f.server_id.clone(), change_key: None }, f.name.clone()));
                }
            }
            if targets.is_empty() {
                bail!("нужна хотя бы одна папка: --folders inbox");
            }
            let calendar = store.folder_by_distinguished(account, "calendar")?.map(|(_, server_id)| FolderId { id: server_id, change_key: None });
            if calendar.is_none() && !rows_only {
                println!("Папка календаря в локальной базе не найдена: подписка CalendarItemNotification пропущена.");
            }
            let mut folder_names: std::collections::HashMap<String, String> = targets.iter().map(|(f, n)| (f.id.clone(), n.clone())).collect();
            if let Some(c) = &calendar {
                folder_names.insert(c.id.clone(), "Календарь".into());
            }
            let subs = notify_subscriptions(&targets, calendar.as_ref(), *rows_only);
            let t = connect(&cli).await?;
            let outcome = async {
                subscribe_and_report(&t, &subs, &folder_names).await?;
                let cid = new_guid();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NotificationEvent>();
                let sink = move |ev: NotificationEvent| {
                    let _ = tx.send(ev);
                };
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(*seconds);
                let started = std::time::Instant::now();
                let mut counts: std::collections::BTreeMap<&'static str, usize> = Default::default();
                let mut cycles = 0usize;
                println!("Поток PendingNotificationRequest: читаю {seconds} с (cid {} символов)", cid.len());
                let mut timed_out = false;
                'outer: loop {
                    cycles += 1;
                    // Будущее потока живёт в этом блоке: выход из него по `break 'outer` закрывает GET.
                    {
                        let stream = t.notification_stream(&cid, &sink);
                        tokio::pin!(stream);
                        loop {
                            tokio::select! {
                                r = &mut stream => {
                                    match r {
                                        Ok(end) => println!("[{:>6.1} с] цикл {cycles} завершён: событий {}, {:.1} с, закрыт сервером: {}", started.elapsed().as_secs_f32(), end.events, end.elapsed.as_secs_f32(), end.finished_by_server),
                                        Err(e) => {
                                            println!("[{:>6.1} с] цикл {cycles} прерван: {e}", started.elapsed().as_secs_f32());
                                            break 'outer;
                                        }
                                    }
                                    break;
                                }
                                Some(ev) = rx.recv() => {
                                    *counts.entry(ev.kind_name()).or_default() += 1;
                                    println!("[{:>6.1} с] {}", started.elapsed().as_secs_f32(), describe_event(&ev, &folder_names));
                                    if matches!(ev, NotificationEvent::Reload) {
                                        subscribe_and_report(&t, &subs, &folder_names).await?;
                                    }
                                }
                                _ = tokio::time::sleep_until(deadline) => {
                                    println!("[{:>6.1} с] время вышло, закрываю поток", started.elapsed().as_secs_f32());
                                    timed_out = true;
                                    break 'outer;
                                }
                            }
                        }
                    }
                    // Между циклами сервер ждёт FinishNotificationRequest.
                    match t.finish_notification_stream(&cid).await {
                        Ok(()) => println!("[{:>6.1} с] FinishNotificationRequest: Ok", started.elapsed().as_secs_f32()),
                        Err(e) => println!("[{:>6.1} с] FinishNotificationRequest: {e}", started.elapsed().as_secs_f32()),
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
                if timed_out {
                    match t.finish_notification_stream(&cid).await {
                        Ok(()) => println!("[{:>6.1} с] FinishNotificationRequest: Ok", started.elapsed().as_secs_f32()),
                        Err(e) => println!("[{:>6.1} с] FinishNotificationRequest: {e}", started.elapsed().as_secs_f32()),
                    }
                }
                // Что успело дойти, пока закрывали.
                while let Ok(ev) = rx.try_recv() {
                    *counts.entry(ev.kind_name()).or_default() += 1;
                    println!("[{:>6.1} с] {}", started.elapsed().as_secs_f32(), describe_event(&ev, &folder_names));
                }
                println!("Итого за {:.1} с: циклов {cycles}, событий по видам {counts:?}", started.elapsed().as_secs_f32());
                Ok::<(), anyhow::Error>(())
            }
            .await;
            t.logoff().await.ok();
            outcome?;
        }
        Cmd::Sql { query } => {
            let store = Store::open(&db_path)?;
            for line in store.debug_query(query)? {
                println!("{line}");
            }
        }
        Cmd::SetPassword | Cmd::ForgetPassword => unreachable!(),
    }
    Ok(())
}

fn aiowa_extract_limit() -> usize {
    SyncOptions::default().attachment_text_chars
}

/// Как изменился `ChangeKey` после операции записи (сами значения не печатаются).
fn describe_change_key(before: &aiowa_core::ItemId, after: &aiowa_core::ItemId) -> &'static str {
    match (&before.change_key, &after.change_key) {
        (_, None) => "в ответе отсутствует",
        (Some(b), Some(a)) if b == a => "тот же",
        _ => "новый",
    }
}

fn print_folder_tree(changes: &[FolderChange]) {
    let folders: Vec<&aiowa_core::Folder> = changes
        .iter()
        .filter_map(|c| match c {
            FolderChange::Create(f) | FolderChange::Update(f) => Some(f),
            FolderChange::Delete(_) => None,
        })
        .collect();
    let roots: Vec<&aiowa_core::Folder> = {
        let ids: std::collections::HashSet<&str> = folders.iter().map(|f| f.id.id.as_str()).collect();
        folders.iter().copied().filter(|f| f.parent_id.as_ref().map(|p| !ids.contains(p.id.as_str())).unwrap_or(true)).collect()
    };
    fn walk(f: &aiowa_core::Folder, all: &[&aiowa_core::Folder], depth: usize) {
        let marker = if f.is_mail() { "" } else { " ·" };
        println!(
            "{}{}{}  [{} / {} непроч.]{}",
            "  ".repeat(depth),
            f.display_name,
            f.distinguished.as_deref().map(|d| format!(" ({d})")).unwrap_or_default(),
            f.total_count,
            f.unread_count,
            marker
        );
        let mut children: Vec<&&aiowa_core::Folder> = all.iter().filter(|c| c.parent_id.as_ref().map(|p| p.id == f.id.id).unwrap_or(false)).collect();
        children.sort_by_key(|c| c.display_name.to_lowercase());
        for c in children {
            walk(c, all, depth + 1);
        }
    }
    let mut roots = roots;
    roots.sort_by_key(|f| f.display_name.to_lowercase());
    for r in roots {
        walk(r, &folders, 0);
    }
    println!("\nВсего папок: {} (· = не почтовая)", folders.len());
    let _ = SyncState(String::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(s: &str) -> i64 {
        s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn all_day_update_compares_civil_dates() {
        // Событие 26.10 в кэше — местные полуночи Москвы; `--end 2026-10-26` (полночь UTC) — та же дата: отказ.
        let cached_start = ms("2026-10-25T21:00:00Z");
        let cached_end = ms("2026-10-26T21:00:00Z");
        assert!(updated_span(true, cached_start, ms("2026-10-26T00:00:00Z")).is_err());
        assert_eq!(updated_span(true, cached_start, ms("2026-10-27T00:00:00Z")).unwrap(), "2026-10-26 – 2026-10-27 (весь день, конец исключая)");
        // `--start` без `--end`: конец из кэша (`26.10T21:00Z` — дата 27.10, конец исключая).
        assert!(updated_span(true, ms("2026-10-27T00:00:00Z"), cached_end).is_err());
        assert!(updated_span(true, ms("2026-10-26T00:00:00Z"), cached_end).is_ok());
        // Западный пояс в кэше (`…T04:00:00Z`) — те же даты.
        assert!(updated_span(true, ms("2026-10-26T04:00:00Z"), ms("2026-10-26T00:00:00Z")).is_err());
        assert!(updated_span(true, ms("2026-10-26T04:00:00Z"), ms("2026-10-27T00:00:00Z")).is_ok());
    }

    /// Разбор как `Cli::try_parse_from`, но без переменных окружения `AIOWA_HOST`, `AIOWA_USER`,
    /// `AIOWA_DB`: у разработчика они бывают заданы (spike/.env.local), а тесты проверяют именно
    /// отсутствие ключей.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        use clap::{CommandFactory, FromArgMatches};
        let cmd = ["host", "user", "db"].into_iter().fold(Cli::command(), |c, id| c.mut_arg(id, |a| a.env(None::<&'static str>)));
        Cli::from_arg_matches(&cmd.try_get_matches_from(args)?)
    }

    #[test]
    fn db_summary_needs_no_account() {
        // Как есть, с окружением: db-summary без --host и --user разбирается и проходит проверку.
        let cli = Cli::try_parse_from(["aiowa", "db-summary"]).expect("db-summary без --host и --user");
        assert!(matches!(cli.cmd, Cmd::DbSummary));
        assert!(require_account(&cli).is_ok());

        let cli = parse(&["aiowa", "db-summary"]).unwrap();
        assert_eq!((cli.host.as_str(), cli.user.as_str(), cli.db.as_ref()), ("", "", None));
        assert!(require_account(&cli).is_ok());
    }

    #[test]
    fn other_commands_require_account() {
        // Разбор проходит (у ключей пустое значение по умолчанию), отказ — понятной ошибкой после него.
        let cli = parse(&["aiowa", "login"]).expect("разбор login без --host и --user");
        let e = require_account(&cli).unwrap_err().to_string();
        assert!(e.contains("не задан сервер") && e.contains("--host") && e.contains("AIOWA_HOST"), "{e}");
        let cli = parse(&["aiowa", "--host", "mail.x.ru", "stats"]).unwrap();
        let e = require_account(&cli).unwrap_err().to_string();
        assert!(e.contains("не задан логин") && e.contains("--user") && e.contains("AIOWA_USER"), "{e}");
        // Одни пробелы — тоже не задано.
        assert!(require_account(&parse(&["aiowa", "--host", " ", "--user", "u", "login"]).unwrap()).is_err());
        assert!(require_account(&parse(&["aiowa", "--host", "mail.x.ru", "--user", "u", "login"]).unwrap()).is_ok());
    }

    #[test]
    fn db_summary_reads_one_database_or_lists_all() {
        let target = |args: &[&str]| db_summary_target(&parse(args).unwrap());
        let db = PathBuf::from(r"D:\x\mail.db");
        assert_eq!(target(&["aiowa", "db-summary"]), SummaryTarget::All);
        assert_eq!(target(&["aiowa", "--host", "mail.x.ru", "db-summary"]), SummaryTarget::All, "учётная запись неполная");
        assert_eq!(target(&["aiowa", "--user", "u", "db-summary"]), SummaryTarget::All);
        assert_eq!(target(&["aiowa", "--host", " ", "--user", "u", "db-summary"]), SummaryTarget::All);
        assert_eq!(target(&["aiowa", "--db", r"D:\x\mail.db", "db-summary"]), SummaryTarget::One(db.clone()));
        assert_eq!(target(&["aiowa", "--host", "mail.x.ru", "--user", "u", "--db", r"D:\x\mail.db", "db-summary"]), SummaryTarget::One(db), "--db важнее учётной записи");
        assert_eq!(
            target(&["aiowa", "--host", "mail.x.ru", "--user", r"NORTHWIND\sokolov", "db-summary"]),
            SummaryTarget::One(default_db_path("mail.x.ru", r"NORTHWIND\sokolov")),
            "по учётной записи — тот же путь, что у окна"
        );
    }

    #[test]
    fn timed_update_compares_moments() {
        assert!(updated_span(false, 1_000, 1_000).is_err());
        assert!(updated_span(false, 2_000, 1_000).is_err());
        assert!(updated_span(false, 1_000, 2_000).is_ok());
    }
}
