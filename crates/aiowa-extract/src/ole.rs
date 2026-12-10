//! Встроенные объекты OLE (docs/obkatka.md п. 53, этап 4): документ Excel, Word или PDF,
//! вставленный в письмо Outlook «объектом», лежит во вложении хранилищем составного файла. Здесь из
//! такого хранилища достаётся сам файл, если он там есть целиком.

use cfb::CompoundFile;
use std::io::{Cursor, Read, Write};
use std::path::Path;

pub(crate) type Cf<'a> = CompoundFile<Cursor<&'a [u8]>>;

/// Больше этого один поток не читается.
pub(crate) const MAX_STREAM: u64 = 64 * 1024 * 1024;

/// Файл, вынутый из объекта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OleFile {
    /// Имя файла, если объект его помнит (упаковщик Windows).
    pub name: Option<String>,
    /// Расширение по содержимому, без точки.
    pub ext: &'static str,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

pub(crate) fn read_stream(cf: &mut Cf<'_>, path: &str) -> Option<Vec<u8>> {
    let mut stream = cf.open_stream(path).ok()?;
    if stream.len() > MAX_STREAM {
        return None;
    }
    let mut buf = Vec::with_capacity(stream.len() as usize);
    stream.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Вид файла по первым байтам: OOXML узнаётся по каталогам внутри архива.
fn sniff(bytes: &[u8]) -> (&'static str, &'static str) {
    if bytes.starts_with(b"%PDF") {
        return ("pdf", "application/pdf");
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let names: Vec<String> = zip::ZipArchive::new(Cursor::new(bytes)).map(|z| z.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).collect()).unwrap_or_default();
        let has = |prefix: &str| names.iter().any(|n| n.starts_with(prefix));
        return if has("word/") {
            ("docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document")
        } else if has("xl/") {
            ("xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
        } else if has("ppt/") {
            ("pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation")
        } else {
            ("zip", "application/zip")
        };
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return ("png", "image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ("jpg", "image/jpeg");
    }
    ("bin", "application/octet-stream")
}

/// Строка до нуля с позиции `at`; позиция сдвигается за ноль.
fn zstr(data: &[u8], at: &mut usize) -> Option<String> {
    let rest = data.get(*at..)?;
    let len = rest.iter().position(|&b| b == 0)?;
    *at += len + 1;
    Some(crate::plain_text(&rest[..len]))
}

/// Файл из потока упаковщика (`\x01Ole10Native`): имя и содержимое.
fn packaged(data: &[u8]) -> Option<(Option<String>, Vec<u8>)> {
    let u32_at = |i: usize| data.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    // Размер, признак, подпись, исходный путь, четыре байта, временный путь с длиной, размер, файл.
    let mut at = 6;
    let label = zstr(data, &mut at)?;
    let source = zstr(data, &mut at)?;
    at += 4;
    let temp = u32_at(at)?;
    at = at.checked_add(4)?.checked_add(temp)?;
    let size = u32_at(at)?;
    at += 4;
    let bytes = data.get(at..at.checked_add(size)?)?.to_vec();
    let name = [label, source].into_iter().map(|n| n.rsplit(['\\', '/']).next().unwrap_or_default().trim().to_string()).find(|n| !n.is_empty());
    Some((name, bytes))
}

/// Хранилище `dir` отдельным составным файлом: так лежат книги и документы старых форматов.
fn standalone(cf: &mut Cf<'_>, dir: &str) -> Option<Vec<u8>> {
    let base = Path::new(if dir.is_empty() { "/" } else { dir });
    let entries: Vec<(std::path::PathBuf, bool)> = cf.walk_storage(base).ok()?.map(|e| (e.path().to_path_buf(), e.is_stream())).collect();
    let clsid = *cf.entry(base).ok()?.clsid();
    let mut out = CompoundFile::create(Cursor::new(Vec::new())).ok()?;
    for (path, is_stream) in entries {
        let Ok(rel) = path.strip_prefix(base) else { continue };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = Path::new("/").join(rel);
        if is_stream {
            let data = read_stream(cf, &path.to_string_lossy())?;
            out.create_stream(&target).ok()?.write_all(&data).ok()?;
        } else {
            out.create_storage(&target).ok()?;
        }
    }
    out.set_storage_clsid("/", clsid).ok()?;
    out.flush().ok()?;
    Some(out.into_inner().into_inner())
}

/// Файл из хранилища объекта `dir` (пустая строка — корень); `None` — целого файла в объекте нет.
pub(crate) fn extract(cf: &mut Cf<'_>, dir: &str) -> Option<OleFile> {
    let has = |cf: &Cf<'_>, name: &str| cf.is_stream(format!("{dir}/{name}"));
    // Документ нового формата (docx, xlsx, pptx) лежит целиком в потоке Package.
    if has(cf, "Package") {
        let bytes = read_stream(cf, &format!("{dir}/Package"))?;
        let (ext, content_type) = sniff(&bytes);
        return Some(OleFile { name: None, ext, content_type, bytes });
    }
    // Любой файл, вставленный «упаковщиком».
    if has(cf, "\u{1}Ole10Native") {
        let data = read_stream(cf, &format!("{dir}/\u{1}Ole10Native"))?;
        let (name, bytes) = packaged(&data)?;
        let (ext, content_type) = sniff(&bytes);
        return Some(OleFile { name, ext, content_type, bytes });
    }
    // PDF, вставленный объектом Acrobat.
    if has(cf, "CONTENTS") {
        let bytes = read_stream(cf, &format!("{dir}/CONTENTS"))?;
        let (ext, content_type) = sniff(&bytes);
        return (ext == "pdf").then_some(OleFile { name: None, ext, content_type, bytes });
    }
    // Документ старого формата — это само хранилище.
    let (ext, content_type) = if has(cf, "Workbook") || has(cf, "Book") {
        ("xls", "application/vnd.ms-excel")
    } else if has(cf, "WordDocument") {
        ("doc", "application/msword")
    } else if has(cf, "PowerPoint Document") {
        ("ppt", "application/vnd.ms-powerpoint")
    } else {
        return None;
    };
    Some(OleFile { name: None, ext, content_type, bytes: standalone(cf, dir)? })
}

/// Файл из объекта, который сам лежит составным файлом (так он идёт в `winmail.dat`).
pub fn extract_from_bytes(bytes: &[u8]) -> Option<OleFile> {
    let mut cf = CompoundFile::open(Cursor::new(bytes)).ok()?;
    extract(&mut cf, "")
}

#[cfg(any(test, feature = "samples"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod tests {
    use super::*;

    /// Составной файл с потоками и хранилищами по путям; имя с «/» на конце — хранилище.
    pub(crate) fn compound(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cf = CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        for (path, data) in entries {
            if let Some(dir) = path.strip_suffix('/') {
                cf.create_storage_all(dir).unwrap();
            } else {
                if let Some(parent) = Path::new(path).parent().filter(|p| p.components().count() > 1) {
                    cf.create_storage_all(parent).unwrap();
                }
                cf.create_stream(path).unwrap().write_all(data).unwrap();
            }
        }
        cf.flush().unwrap();
        cf.into_inner().into_inner()
    }

    pub(crate) fn docx() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("word/document.xml", options).unwrap();
        zip.write_all("<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>Смета работ</w:t></w:r></w:p></w:body></w:document>".as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn files_come_out_of_embedded_objects() {
        // Документ Word нового формата.
        let word = extract_from_bytes(&compound(&[("/Package", &docx()), ("/\u{1}CompObj", b"x")])).unwrap();
        assert_eq!((word.ext, word.name.as_deref()), ("docx", None));
        assert!(matches!(crate::extract_text(Some("объект.docx"), None, &word.bytes, 1000), crate::Extraction::Text(t) if t == "Смета работ"));
        // Файл из упаковщика: имя и содержимое.
        let mut native = Vec::new();
        native.extend_from_slice(&0u32.to_le_bytes());
        native.extend_from_slice(&2u16.to_le_bytes());
        native.extend_from_slice(b"report.pdf\0C:\\Docs\\report.pdf\0");
        native.extend_from_slice(&[0, 0, 3, 0]);
        native.extend_from_slice(&9u32.to_le_bytes());
        native.extend_from_slice(b"C:\\T\\r.p\0");
        native.extend_from_slice(&13u32.to_le_bytes());
        native.extend_from_slice(b"%PDF-1.4 body");
        native.extend_from_slice(b"trailer");
        let packed = extract_from_bytes(&compound(&[("/\u{1}Ole10Native", &native)])).unwrap();
        assert_eq!((packed.name.as_deref(), packed.ext, packed.bytes.as_slice()), (Some("report.pdf"), "pdf", &b"%PDF-1.4 body"[..]));
        // PDF объектом Acrobat.
        assert_eq!(extract_from_bytes(&compound(&[("/CONTENTS", b"%PDF-1.7 x")])).unwrap().ext, "pdf");
        // Книга старого формата — хранилище целиком, вместе с вложенными хранилищами.
        let outer = compound(&[("/obj/Workbook", b"book-bytes"), ("/obj/sub/inner", b"deep"), ("/other", b"no")]);
        let mut cf = CompoundFile::open(Cursor::new(outer.as_slice())).unwrap();
        let book = extract(&mut cf, "/obj").unwrap();
        assert_eq!(book.ext, "xls");
        let mut inner = CompoundFile::open(Cursor::new(book.bytes.as_slice())).unwrap();
        assert_eq!((read_stream(&mut inner, "/Workbook").unwrap(), read_stream(&mut inner, "/sub/inner").unwrap(), inner.exists("/other")), (b"book-bytes".to_vec(), b"deep".to_vec(), false));
        // Объект без целого файла (формула, рисунок).
        assert!(extract_from_bytes(&compound(&[("/Equation Native", b"x")])).is_none());
        assert!(extract_from_bytes(b"not a compound file").is_none());
    }
}
