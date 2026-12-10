//! Вложенные письма для агента (MCP, docs/obkatka.md п. 53, этап 3). Письмо, пересланное «как
//! вложение», агент читает как письмо: шапка, текст и его собственные вложения — каждое со своим
//! `attachment_id`, с которым работают те же инструменты, что с любым вложением.
//!
//! Вложение вложенного письма на сервере отдельно не лежит: оно внутри файла письма-родителя.
//! Когда агент читает вложенное письмо, его вложения вынимаются в кэш и получают строки в базе
//! (`Store::save_nested_attachment`, схема v22). В списке вложений самого письма их нет; имя и
//! текст такого вложения идут в поиск, как у любого файла письма. Письмо внутри вложенного письма —
//! такое же вложение `kind: message` и читается тем же способом; вложения писем глубже `DEPTH_MAX`
//! не вынимаются.
//!
//! Окно пользуется тем же (п. 55): когда во вложенном письме щёлкают его вложение, файлы письма
//! вынимаются так же (`file_parts`), и вложение открывается своим окном просмотра, как вложение
//! письма ящика, — на любой глубине до `DEPTH_MAX`.
//!
//! Письмо разбирается в любой упаковке (`aiowa_extract::read_letter`, п. 53, этап 4): MIME (`.eml`,
//! `message/rfc822`), файл Outlook `.msg`, `winmail.dat` и подписанное или зашифрованное
//! `smime.p7m`. Два последних — контейнеры: у письма ящика в них лежит оно само, и агенту вместо
//! контейнера идёт его содержимое (`mcp_tools`), а строки и файлы заводятся так же, как у вложенного
//! письма.

use crate::inline::{self, Reading};
use crate::ondemand::OnDemand;
use crate::sync::SyncState;
use crate::{err, AppState, CmdResult};
use aiowa_ai::mailtext::strip_invisible;
use aiowa_core::AccountId;
use aiowa_extract::{Extraction, Letter, LetterFormat, MessageAttachment, MessagePerson, ParsedMessage};
use aiowa_store::{AttachmentRow, AttachmentText, Store};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use tracing::warn;

/// Вложения писем глубже этого не вынимаются (1 — письмо, приложенное к письму ящика).
pub(crate) const DEPTH_MAX: usize = 4;
/// Больше этого письмо не разбирается (оно целиком в памяти).
const MESSAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Сколько вложений одного письма вынимается.
const PARTS_MAX: usize = 100;

/// Вложенное письмо, как его видит агент.
pub(crate) struct Nested {
    pub subject: Option<String>,
    pub from: Vec<MessagePerson>,
    pub to: Vec<MessagePerson>,
    pub cc: Vec<MessagePerson>,
    pub date_ms: Option<i64>,
    /// Текст с метками картинок и вложения письма — как у письма ящика.
    pub reading: Reading,
    /// Глубина вложенности: 1 — письмо приложено к письму ящика.
    pub depth: usize,
    /// Вложений в письме всего (вместе с картинками текста).
    pub parts: usize,
    /// Вложения не вынуты: письмо лежит глубже `DEPTH_MAX`.
    pub too_deep: bool,
    /// Сколько вложений вынуть не удалось или не стали (их больше `PARTS_MAX`).
    pub left: usize,
    /// Упаковка письма: MIME, файл Outlook или `winmail.dat`.
    pub format: LetterFormat,
    /// Письмо подписано (S/MIME); подпись не проверялась.
    pub signed: bool,
    /// Письмо зашифровано (S/MIME).
    pub encrypted: bool,
    /// Зашифровано и не расшифровано: ключа на этом компьютере нет, содержимого нет.
    pub locked: bool,
}

/// Глубина вложенности вложения: 1 — вложение письма ящика.
pub(crate) fn depth(store: &Store, row: &AttachmentRow) -> usize {
    let mut depth = 1;
    let mut parent = row.parent_pk;
    // Предел — от петли, которой быть не должно.
    while let Some(pk) = parent.filter(|_| depth < 64) {
        depth += 1;
        parent = store.attachment(pk).ok().flatten().and_then(|p| p.parent_pk);
    }
    depth
}

const NOT_A_LETTER: &str = "Вложение не читается как письмо: читайте файл по path";

/// Файл письма целиком в памяти.
fn letter_bytes(path: &Path) -> CmdResult<Vec<u8>> {
    let len = std::fs::metadata(path).map(|m| m.len()).map_err(|_| "Файл вложения недоступен".to_string())?;
    if len > MESSAGE_MAX_BYTES {
        return Err("Письмо слишком большое для разбора: читайте файл по path".into());
    }
    std::fs::read(path).map_err(|_| "Файл вложения недоступен".to_string())
}

/// У письма есть хоть что-то из шапки.
fn headless(m: &ParsedMessage) -> bool {
    m.from.is_empty() && m.to.is_empty() && m.subject.is_none() && m.date_ms.is_none()
}

/// Письмо в MIME простым разбором — как его читает окно. Номера вложений у него те же, что у
/// `parse`: раскрытые файлы `winmail.dat` тот ставит в конец списка.
fn parse_mime(path: &Path) -> CmdResult<ParsedMessage> {
    let bytes = letter_bytes(path)?;
    // Разбор снисходителен и к файлу, который письмом не является.
    aiowa_extract::parse_message(&bytes).filter(|m| !headless(m)).ok_or_else(|| NOT_A_LETTER.to_string())
}

fn parse(path: &Path) -> CmdResult<Letter> {
    let bytes = letter_bytes(path)?;
    let letter = aiowa_extract::read_letter(&bytes, &crate::smime_key::decrypt).ok_or_else(|| NOT_A_LETTER.to_string())?;
    // Разбор MIME снисходителен и к файлу, который письмом не является: у письма есть хоть что-то
    // из шапки. У содержимого подписи и у `winmail.dat` шапки может не быть — она у письма снаружи.
    if headless(&letter.message) && letter.format == LetterFormat::Mime && !letter.signed && !letter.encrypted {
        return Err(NOT_A_LETTER.into());
    }
    Ok(letter)
}

/// Вложение `index` письма `parent` — строкой в базе и файлом в кэше, с извлечённым текстом.
fn materialize(store: &Store, parent: &AttachmentRow, index: usize, part: &MessageAttachment) -> aiowa_store::Result<AttachmentRow> {
    let text = match aiowa_extract::extract_text(part.name.as_deref(), part.content_type.as_deref(), &part.bytes, aiowa_extract::DEFAULT_MAX_CHARS) {
        Extraction::Text(t) => AttachmentText::Extracted(t),
        Extraction::Unsupported => AttachmentText::Unsupported,
        Extraction::Failed(e) => AttachmentText::Failed(e),
    };
    store.save_nested_attachment(parent, index, part.name.as_deref(), part.content_type.as_deref(), part.content_id.as_deref(), part.inline, &part.bytes, text)
}

/// Вложения письма `row` (разобранного в `m`), которые отбирает `want` (по номеру части и самому
/// вложению), — строками в базе и файлами в кэше, с номерами частей в письме. Вынутое раньше и
/// лежащее на диске не трогается. Второе значение — сколько вложений вынуть не удалось или не стали
/// (их больше `PARTS_MAX`).
fn rows_of(store: &Store, row: &AttachmentRow, m: &ParsedMessage, want: impl Fn(usize, &MessageAttachment) -> bool) -> CmdResult<(Vec<(usize, AttachmentRow)>, usize)> {
    let known: HashMap<usize, AttachmentRow> = store.attachments_of_parent(row.attachment_pk).map_err(err)?.into_iter().filter_map(|r| r.nested_index().map(|index| (index, r))).collect();
    let mut rows = Vec::new();
    let mut left = 0;
    for (index, part) in m.attachments.iter().enumerate().filter(|(index, part)| want(*index, part)) {
        if index >= PARTS_MAX {
            left += 1;
            continue;
        }
        if let Some(found) = known.get(&index).filter(|r| r.local_path.as_deref().is_some_and(Path::is_file)) {
            rows.push((index, found.clone()));
            continue;
        }
        match materialize(store, row, index, part) {
            Ok(saved) => rows.push((index, saved)),
            Err(e) => {
                warn!(attachment_pk = row.attachment_pk, index, error = %e, "вложение вложенного письма не вынуто");
                left += 1;
            }
        }
    }
    Ok((rows, left))
}

/// Файлы вложенного письма `row` для окна (docs/obkatka.md п. 55): его вложения без картинок
/// текста — строками в базе и файлами в кэше, с теми же номерами частей, что у
/// `attachment_message`. `None` — письмо лежит глубже `DEPTH_MAX`, его вложения не вынимаются.
/// Работа блокирующая.
pub(crate) fn file_parts(store: &Store, row: &AttachmentRow, path: &Path) -> CmdResult<Option<Vec<(usize, AttachmentRow)>>> {
    if depth(store, row) > DEPTH_MAX {
        return Ok(None);
    }
    // Окно нумерует вложения письма простым разбором MIME (`embedded.rs`), и здесь он же: файлы,
    // которые добавляет раскрытый `winmail.dat`, окну не показываются и ради него не вынимаются.
    let m = parse_mime(path)?;
    let (rows, _) = rows_of(store, row, &m, |_, part| !part.inline)?;
    Ok(Some(rows))
}

/// Прочитать вложенное письмо `row` из файла `path`: шапка, текст с метками картинок, вложения.
/// Вложения письма при первом чтении вынимаются в кэш; работа блокирующая.
pub(crate) fn read(store: &Store, account: AccountId, row: &AttachmentRow, path: &Path) -> CmdResult<Nested> {
    let letter = parse(path)?;
    let (format, signed, encrypted, locked) = (letter.format, letter.signed, letter.encrypted, letter.locked);
    // Раскрытый `winmail.dat` и файл подписи читателю не показываются и в кэш не вынимаются.
    let hidden = letter.hidden;
    let m = letter.message;
    let depth = depth(store, row);
    let too_deep = depth > DEPTH_MAX;
    let (rows, left) = if too_deep {
        (Vec::new(), 0)
    } else {
        let (rows, left) = rows_of(store, row, &m, |index, _| !hidden.contains(&index))?;
        (rows.into_iter().map(|(_, r)| r).collect::<Vec<_>>(), left)
    };
    let mut reading = match (m.html.as_deref(), m.text) {
        // Отправитель не передаётся: повторы картинок подписи считаются по письмам ящика, а это
        // письмо в нём не лежит; подписью здесь считается только мелкая картинка.
        (Some(html), _) => {
            let options = inline::Options { with_quoted: false, signature_marks: false, keep_data_images: true };
            inline::read_html(store, account, row.item_pk, None, html, rows, options, &mut inline::Signatures::default())
        }
        (None, text) => inline::read_plain(text.unwrap_or_default(), rows),
    };
    reading.text = crate::advice::tidy(&strip_invisible(&reading.text));
    Ok(Nested { subject: m.subject, from: m.from, to: m.to, cc: m.cc, date_ms: m.date_ms, reading, depth, parts: m.attachments.len() - hidden.len(), too_deep, left, format, signed, encrypted, locked })
}

/// Файл письма-родителя. Тип будущего назван явно: `ensure_cached` и `restore` зовут друг друга.
fn parent_file<'a>(state: &'a AppState, sync: &'a SyncState, od: &'a OnDemand, parent_pk: i64) -> Pin<Box<dyn Future<Output = CmdResult<PathBuf>> + Send + 'a>> {
    Box::pin(crate::ondemand::ensure_cached(state, sync, od, parent_pk))
}

/// Файл вложения вложенного письма пропал из кэша (вытеснен по квоте): вынуть его из письма-родителя
/// заново. Родитель при необходимости скачивается с сервера или так же вынимается из своего.
pub(crate) async fn restore(state: &AppState, sync: &SyncState, od: &OnDemand, row: &AttachmentRow) -> CmdResult<PathBuf> {
    const GONE: &str = "Этого вложения больше нет во вложенном письме";
    let (Some(parent_pk), Some(index)) = (row.parent_pk, row.nested_index()) else { return Err(GONE.into()) };
    let parent = state.store.attachment(parent_pk).map_err(err)?.ok_or_else(|| GONE.to_string())?;
    let parent_path = parent_file(state, sync, od, parent_pk).await?;
    let store = state.store.clone();
    tauri::async_runtime::spawn_blocking(move || -> CmdResult<PathBuf> {
        let m = parse(&parent_path)?.message;
        let part = m.attachments.get(index).ok_or_else(|| GONE.to_string())?;
        let saved = materialize(&store, &parent, index, part).map_err(err)?;
        saved.local_path.filter(|p| p.is_file()).ok_or_else(|| GONE.to_string())
    })
    .await
    .map_err(err)?
}

#[cfg(test)]
pub(crate) mod testing {
    /// Письмо с таблицей, картинкой в тексте, файлом и ещё одним письмом внутри (а в том — файл).
    pub(crate) const OUTER: &str = concat!(
        "From: Petrov <petrov@example.ru>\r\n",
        "To: Ivanov <ivanov@example.ru>, Sidorov <sidorov@example.ru>\r\n",
        "Cc: Office <office@example.ru>\r\n",
        "Subject: Report for October\r\n",
        "Date: Mon, 02 Nov 2026 10:15:00 +0300\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"b1\"\r\n",
        "\r\n",
        "--b1\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "\r\n",
        "<p>See the scheme <img src=\"cid:pic@x\"> and the table</p>",
        "<table><tr><td>Item</td><td>Qty</td></tr><tr><td>Bolt</td><td>12</td></tr></table>",
        "<img src=\"data:image/png;base64,AAAA\">\r\n",
        "--b1\r\n",
        "Content-Type: image/png\r\n",
        "Content-ID: <pic@x>\r\n",
        "Content-Disposition: inline\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--b1\r\n",
        "Content-Type: text/plain; name=\"notes.txt\"\r\n",
        "Content-Disposition: attachment; filename=\"notes.txt\"\r\n",
        "\r\n",
        "Transformer protocol\r\n",
        "--b1\r\n",
        "Content-Type: message/rfc822\r\n",
        "Content-Disposition: attachment\r\n",
        "\r\n",
        "From: Sidorov <sidorov@example.ru>\r\n",
        "To: Petrov <petrov@example.ru>\r\n",
        "Subject: Inner letter\r\n",
        "Date: Sun, 01 Nov 2026 09:00:00 +0300\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"b2\"\r\n",
        "\r\n",
        "--b2\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Inner text about the breaker\r\n",
        "--b2\r\n",
        "Content-Type: text/plain; name=\"deep.txt\"\r\n",
        "Content-Disposition: attachment; filename=\"deep.txt\"\r\n",
        "\r\n",
        "Deep file about the switchgear\r\n",
        "--b2--\r\n",
        "--b1--\r\n",
    );
}

#[cfg(test)]
mod tests {
    use super::testing::OUTER;
    use super::*;
    use aiowa_core::{AttachmentMeta, BodyType, FlagStatus, Folder, FolderId, Importance, ItemId, MessageBody, MessageFull, MessageMeta, Participant};

    fn store_with_eml(tag: &str) -> (Store, AccountId, AttachmentRow) {
        let dir = std::env::temp_dir().join(format!("aiowa-nested-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.join("mail.db")).unwrap();
        let acc = store.account("h", "u").unwrap();
        let inbox = Folder { id: FolderId { id: "I".into(), change_key: None }, parent_id: None, display_name: "Входящие".into(), distinguished: Some("inbox".into()), folder_class: Some("IPF.Note".into()), total_count: 1, unread_count: 0, child_folder_count: 0 };
        store.upsert_folders(acc, &[inbox]).unwrap();
        let (folder_pk, _) = store.folder_by_distinguished(acc, "inbox").unwrap().unwrap();
        let when: jiff::Timestamp = "2026-11-20T08:00:00Z".parse().unwrap();
        let message = MessageFull {
            meta: MessageMeta {
                item_id: ItemId { id: "A".into(), change_key: Some("ck".into()) },
                parent_folder_id: None,
                conversation_id: None,
                internet_message_id: None,
                item_class: Some("IPM.Note".into()),
                subject: Some("Пересылаю".into()),
                from: Some(Participant { name: Some("Надзор".into()), email: Some("n@x.ru".into()), routing_type: Some("SMTP".into()) }),
                sender: None,
                display_to: None,
                received_at: Some(when),
                sent_at: Some(when),
                last_modified_at: None,
                is_read: true,
                is_draft: false,
                has_attachments: true,
                importance: Importance::Normal,
                flag: FlagStatus::NotFlagged,
                size: Some(1000),
                preview: None,
                last_verb: None,
                last_verb_at: None,
            },
            to: vec![],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            body: Some(MessageBody { body_type: BodyType::Html, unique_body: Some("<p>См. вложенное письмо.</p>".into()), full_body: None, is_truncated: false }),
            attachments: vec![AttachmentMeta { id: "eml".into(), name: Some("Report for October.eml".into()), content_type: Some("message/rfc822".into()), size: Some(OUTER.len() as i64), is_inline: false, content_id: None }],
        };
        store.store_full_messages(acc, folder_pk, &[message]).unwrap();
        let item_pk = store.search(acc, "пересылаю", 5).unwrap()[0].item_pk;
        let row = store.attachments_of_item(item_pk).unwrap().remove(0);
        store.save_attachment(&row.todo(), OUTER.as_bytes(), None, AttachmentText::Unsupported).unwrap();
        let row = store.attachment(row.attachment_pk).unwrap().unwrap();
        (store, acc, row)
    }

    #[test]
    fn nested_letter_is_read_with_its_own_attachments() {
        let (store, acc, row) = store_with_eml("read");
        let path = row.local_path.clone().unwrap();
        let n = read(&store, acc, &row, &path).unwrap();
        assert_eq!((n.subject.as_deref(), n.depth, n.parts, n.too_deep, n.left), (Some("Report for October"), 1, 3, false, 0));
        assert_eq!((n.from.len(), n.to.len(), n.cc.len()), (1, 2, 1));
        assert!(n.date_ms.is_some());
        // Вложения письма: файл, письмо внутри и картинка текста — каждое со своей строкой и файлом.
        let view: Vec<(Option<&str>, &str, bool, bool)> = n.reading.listed.iter().map(|l| (l.row.name.as_deref(), l.kind, l.inline, l.signature)).collect();
        assert_eq!(view, [(Some("notes.txt"), "file", false, false), (Some("Inner letter.eml"), "message", false, false), (None, "image", true, true)], "мелкая картинка текста — значок подписи");
        assert!(n.reading.listed.iter().all(|l| l.row.parent_pk == Some(row.attachment_pk) && l.row.local_path.as_deref().is_some_and(Path::is_file)));
        // Текст: таблица — таблицей, зашитая картинка не вынута и в текст не попала.
        let text = &n.reading.text;
        assert!(text.contains("See the scheme") && text.contains("| Item | Qty |") && text.contains("| Bolt | 12 |"), "{text}");
        assert!(!text.contains("base64") && !text.contains("[image:"), "{text}");
        // В списке вложений самого письма ничего не прибавилось, а поиск по письму видит вынутое.
        assert_eq!(store.attachments_of_item(row.item_pk).unwrap().len(), 1);
        let found = |q: &str| store.search(acc, q, 5).unwrap().len();
        // Текст письма, лежащего внутри, идёт вместе с текстом его файлов (этап 4): файл уровнем
        // глубже находится сразу, ещё до чтения того письма.
        assert_eq!((found("notes"), found("transformer"), found("switchgear")), (1, 1, 1));

        // Повторное чтение новых строк не заводит.
        let again = read(&store, acc, &row, &path).unwrap();
        assert_eq!(again.reading.listed.iter().map(|l| l.row.attachment_pk).collect::<Vec<_>>(), n.reading.listed.iter().map(|l| l.row.attachment_pk).collect::<Vec<_>>());
        assert_eq!(store.attachments_of_parent(row.attachment_pk).unwrap().len(), 3);

        // Письмо внутри письма читается так же: глубина 2, свой файл.
        let inner = n.reading.listed[1].row.clone();
        let inner_path = inner.local_path.clone().unwrap();
        let deep = read(&store, acc, &inner, &inner_path).unwrap();
        assert_eq!((deep.subject.as_deref(), deep.depth, deep.parts), (Some("Inner letter"), 2, 1));
        assert!(deep.reading.text.contains("Inner text about the breaker"), "{}", deep.reading.text);
        assert_eq!(deep.reading.listed.iter().map(|l| (l.row.name.as_deref(), l.kind)).collect::<Vec<_>>(), [(Some("deep.txt"), "file")]);
        assert_eq!(found("switchgear"), 1);
        assert_eq!(super::depth(&store, &deep.reading.listed[0].row), 3);

        // Файл вынутого вложения пропал из кэша — чтение письма кладёт его заново под тем же ключом.
        let notes = n.reading.listed[0].row.clone();
        std::fs::remove_file(notes.local_path.as_deref().unwrap()).unwrap();
        let third = read(&store, acc, &row, &path).unwrap();
        assert_eq!(third.reading.listed[0].row.attachment_pk, notes.attachment_pk);
        assert_eq!(std::fs::read_to_string(third.reading.listed[0].row.local_path.as_deref().unwrap()).unwrap().trim(), "Transformer protocol");

        // Не письмо и составной файл, который письмом Outlook не является, — отказ с объяснением.
        std::fs::write(&path, b"%PDF-1.7 not a letter").unwrap();
        assert!(read(&store, acc, &row, &path).is_err());
        std::fs::write(&path, [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0]).unwrap();
        assert!(read(&store, acc, &row, &path).is_err_and(|e| e.contains("не читается как письмо")));
    }

    /// Этап 4: у подписанного письма с `winmail.dat` внутри окно и агент нумеруют вложения
    /// одинаково — строки в базе у них общие. Агенту не показываются подпись и сам `winmail.dat`,
    /// а файлы из него стоят после собственных вложений письма.
    #[test]
    fn window_and_agent_number_the_parts_of_a_letter_alike() {
        use base64::Engine as _;
        let (store, acc, row) = store_with_eml("numbers");
        let path = row.local_path.clone().unwrap();
        let packed = base64::engine::general_purpose::STANDARD.encode(aiowa_extract::samples::tnef());
        let eml = format!(
            concat!(
                "From: Sokolov <sokolov@northwind.example>\r\nSubject: Signed with winmail\r\nMIME-Version: 1.0\r\n",
                "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; micalg=sha-256; boundary=\"s\"\r\n\r\n",
                "--s\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
                "--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nOwn text of the letter\r\n",
                "--b\r\nContent-Type: text/plain; name=\"first.txt\"\r\nContent-Disposition: attachment; filename=\"first.txt\"\r\n\r\nfirst\r\n",
                "--b\r\nContent-Type: application/ms-tnef; name=\"winmail.dat\"\r\nContent-Disposition: attachment; filename=\"winmail.dat\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
                "--b\r\nContent-Type: text/plain; name=\"last.txt\"\r\nContent-Disposition: attachment; filename=\"last.txt\"\r\n\r\nlast\r\n",
                "--b--\r\n",
                "--s\r\nContent-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7s\"\r\n\r\nMIIB\r\n",
                "--s--\r\n"
            ),
            packed
        );
        std::fs::write(&path, eml).unwrap();

        // Окно: простой разбор письма — все его части по порядку.
        let parts = file_parts(&store, &row, &path).unwrap().unwrap();
        assert_eq!(parts.iter().map(|(i, r)| (*i, r.name.as_deref().unwrap())).collect::<Vec<_>>(), [(0, "first.txt"), (1, "winmail.dat"), (2, "last.txt"), (3, "smime.p7s")]);
        // Агент: подписи и winmail.dat нет, файлы из него — в конце; текст — свой, а не из winmail.dat.
        let n = read(&store, acc, &row, &path).unwrap();
        assert_eq!((n.signed, n.encrypted, n.parts, n.left, n.format), (true, false, 5, 0, LetterFormat::Mime));
        assert_eq!(n.reading.listed.iter().map(|l| (l.row.name.as_deref().unwrap(), l.kind)).collect::<Vec<_>>(), [("first.txt", "file"), ("last.txt", "file"), ("протокол.txt", "file"), ("Акт осмотра.eml", "message"), ("Смета.docx", "file")]);
        assert_eq!(n.reading.text.trim(), "Own text of the letter");
        // Строки общих частей — одни и те же, номера частей — те же.
        let window: HashMap<usize, i64> = parts.iter().map(|(i, r)| (*i, r.attachment_pk)).collect();
        let agent: HashMap<usize, i64> = n.reading.listed.iter().map(|l| (l.row.nested_index().unwrap(), l.row.attachment_pk)).collect();
        assert_eq!((agent[&0], agent[&2]), (window[&0], window[&2]));
        let mut numbers: Vec<usize> = agent.keys().copied().collect();
        numbers.sort_unstable();
        assert_eq!(numbers, [0, 2, 4, 5, 6], "части 1 и 3 — winmail.dat и подпись");
        // Файл, вынутый из winmail.dat, после вытеснения из кэша достаётся по тому же номеру.
        let moved = n.reading.listed.iter().find(|l| l.row.name.as_deref() == Some("протокол.txt")).unwrap();
        assert_eq!(std::fs::read_to_string(moved.row.local_path.as_deref().unwrap()).unwrap(), "Трансформатор Т-1: норма");
        let again = parse(&path).unwrap();
        assert_eq!(again.message.attachments[moved.row.nested_index().unwrap()].name.as_deref(), Some("протокол.txt"));
    }

    #[test]
    fn window_takes_out_only_files_of_a_nested_letter() {
        let (store, acc, row) = store_with_eml("window");
        let path = row.local_path.clone().unwrap();
        // Окно вынимает файлы письма без картинки текста, с номерами частей, как их отдаёт разбор.
        let parts = file_parts(&store, &row, &path).unwrap().unwrap();
        assert_eq!(parts.iter().map(|(i, r)| (*i, r.name.as_deref(), r.content_type.as_deref())).collect::<Vec<_>>(), [(0, Some("notes.txt"), Some("text/plain")), (1, Some("Inner letter.eml"), Some("message/rfc822"))]);
        assert!(parts.iter().all(|(_, r)| r.parent_pk == Some(row.attachment_pk) && !r.is_inline && r.local_path.as_deref().is_some_and(Path::is_file)));
        assert_eq!(store.attachments_of_parent(row.attachment_pk).unwrap().len(), 2, "картинка текста окну не нужна");
        assert_eq!(store.attachments_of_item(row.item_pk).unwrap().len(), 1, "в списке вложений самого письма ничего не прибавилось");

        // Повторный щелчок строк не заводит; чтение агентом добирает картинку и держит те же ключи.
        let again = file_parts(&store, &row, &path).unwrap().unwrap();
        assert_eq!(again.iter().map(|(_, r)| r.attachment_pk).collect::<Vec<_>>(), parts.iter().map(|(_, r)| r.attachment_pk).collect::<Vec<_>>());
        let n = read(&store, acc, &row, &path).unwrap();
        assert_eq!(n.reading.listed.len(), 3);
        assert!(parts.iter().all(|(_, r)| n.reading.listed.iter().any(|l| l.row.attachment_pk == r.attachment_pk)));

        // Письмо внутри письма — второй уровень: его файлы вынимаются тем же способом.
        let inner = parts[1].1.clone();
        let deep = file_parts(&store, &inner, inner.local_path.as_deref().unwrap()).unwrap().unwrap();
        assert_eq!(deep.iter().map(|(i, r)| (*i, r.name.as_deref())).collect::<Vec<_>>(), [(0, Some("deep.txt"))]);
        assert_eq!(depth(&store, &deep[0].1), 3);
        assert_eq!(store.search(acc, "switchgear", 5).unwrap().len(), 1, "текст файла второго уровня ищется");

        // Файл вынутого вложения пропал из кэша — следующий щелчок кладёт его заново под тем же ключом.
        std::fs::remove_file(parts[0].1.local_path.as_deref().unwrap()).unwrap();
        let third = file_parts(&store, &row, &path).unwrap().unwrap();
        assert_eq!(third[0].1.attachment_pk, parts[0].1.attachment_pk);
        assert!(third[0].1.local_path.as_deref().is_some_and(Path::is_file));

        // Глубже предела вложения не вынимаются: окно отдаст их системе.
        let mut parent = row.clone();
        for _ in 0..DEPTH_MAX {
            parent = store.save_nested_attachment(&parent, 50, Some("Letter.eml"), Some("message/rfc822"), None, false, OUTER.as_bytes(), AttachmentText::Unsupported).unwrap();
        }
        assert!(file_parts(&store, &parent, &path).unwrap().is_none());
        assert!(store.attachments_of_parent(parent.attachment_pk).unwrap().is_empty());
    }

    /// Проверка на настоящем письме из кэша вложений (не в CI):
    /// `cargo test -p aiowa-desktop live_eml_window_parts -- --ignored --nocapture`.
    /// `AIOWA_LIVE_EML` — путь к файлу письма `.eml`. Письмо кладётся во временную базу, его файлы
    /// вынимаются уровень за уровнем, как это делает окно; печатаются только счётчики, типы и
    /// размеры: ни тем, ни имён, ни адресов.
    #[test]
    #[ignore]
    fn live_eml_window_parts() {
        let Some(file) = std::env::var("AIOWA_LIVE_EML").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("нужна AIOWA_LIVE_EML");
            return;
        };
        let bytes = std::fs::read(&file).expect("файл письма читается");
        let (store, _, row) = store_with_eml("live");
        store.save_attachment(&row.todo(), &bytes, None, AttachmentText::Unsupported).unwrap();
        let mut level = vec![store.attachment(row.attachment_pk).unwrap().unwrap()];
        for depth_now in 1..=DEPTH_MAX + 1 {
            let mut letters = Vec::new();
            for letter in &level {
                let path = letter.local_path.clone().expect("письмо лежит в кэше");
                let Some(parts) = file_parts(&store, letter, &path).expect("письмо разбирается") else {
                    eprintln!("уровень {depth_now}: глубже предела, файлы не вынимаются");
                    continue;
                };
                let types: Vec<String> = parts.iter().map(|(_, r)| r.content_type.clone().unwrap_or_default()).collect();
                let sizes: Vec<i64> = parts.iter().map(|(_, r)| r.size.unwrap_or(0)).collect();
                eprintln!("уровень {depth_now}: файлов {}, типы {types:?}, размеры {sizes:?}", parts.len());
                for (_, part) in parts {
                    let on_disk = part.local_path.clone().filter(|p| p.is_file()).expect("файл вынут в кэш");
                    if crate::embedded::is_message_file(part.name.as_deref(), part.content_type.as_deref(), &on_disk) {
                        let m = parse(&on_disk).expect("письмо внутри письма читается").message;
                        eprintln!("  письмо внутри: тема есть {}, от кого {}, кому {}, текст {} симв., частей {}", m.subject.is_some(), m.from.len(), m.to.len(), m.html.or(m.text).map(|t| t.chars().count()).unwrap_or(0), m.attachments.len());
                        letters.push(part);
                    }
                }
            }
            if letters.is_empty() {
                break;
            }
            level = letters;
        }
    }

    #[test]
    fn letters_deeper_than_the_limit_keep_their_attachments_inside() {
        let (store, acc, row) = store_with_eml("deep");
        let path = row.local_path.clone().unwrap();
        // Цепочка «письмо в письме» глубже предела: строки-родители без файлов, читается последняя.
        let mut parent = row.clone();
        for level in 0..DEPTH_MAX {
            parent = store.save_nested_attachment(&parent, 0, Some("Letter.eml"), Some("message/rfc822"), None, false, OUTER.as_bytes(), AttachmentText::Unsupported).unwrap();
            assert_eq!(depth(&store, &parent), level + 2);
        }
        let n = read(&store, acc, &parent, &path).unwrap();
        assert_eq!((n.depth, n.too_deep, n.parts), (DEPTH_MAX + 1, true, 3));
        assert!(n.reading.listed.is_empty() && n.reading.text.contains("See the scheme"));
        assert!(store.attachments_of_parent(parent.attachment_pk).unwrap().is_empty(), "глубже предела вложения не вынимаются");
    }
}
