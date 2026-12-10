//! RTF из писем Outlook (docs/obkatka.md п. 53, этап 4). Тело письма в файле `.msg` и в
//! `winmail.dat` лежит сжатым RTF. Здесь — распаковка (`decompress`) и чтение: если письмо было в
//! HTML и Outlook завернул его в RTF, возвращается исходный HTML (`to_html`), иначе — текст
//! (`to_text`).

use crate::codepage;
use std::collections::HashMap;

/// Больше этого распакованное тело не бывает: защита от испорченного заголовка.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// Начальное содержимое словаря сжатия (MS-OXRTFCP, 207 байт).
const DICTIONARY: &[u8] = b"{\\rtf1\\ansi\\mac\\deff0\\deftab720{\\fonttbl;}{\\f0\\fnil \\froman \\fswiss \\fmodern \\fscript \\fdecor MS Sans SerifSymbolArialTimes New RomanCourier{\\colortbl\\red0\\green0\\blue0\r\n\\par \\pard\\plain\\f0\\fs20\\b\\i\\u\\tab\\tx";

/// Распаковать сжатый RTF: `LZFu` — сжатый, `MELA` — лежит как есть. `None` — это не он.
pub fn decompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 16 {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    // Первое поле — размер всего, что идёт после него.
    let end = (u32_at(0) as usize).saturating_add(4).min(data.len());
    let raw_size = (u32_at(4) as usize).min(MAX_BYTES);
    match u32_at(8) {
        0x414C_454D => Some(data[16..].iter().copied().take(raw_size).collect()),
        0x7546_5A4C => {
            let mut dict = [0u8; 4096];
            dict[..DICTIONARY.len()].copy_from_slice(DICTIONARY);
            let mut at = DICTIONARY.len();
            let mut out = Vec::with_capacity(raw_size.min(1 << 20));
            let mut i = 16;
            'runs: while i < end {
                let control = data[i];
                i += 1;
                for bit in 0..8 {
                    if control & (1 << bit) == 0 {
                        let Some(&b) = data.get(i).filter(|_| i < end) else { break 'runs };
                        i += 1;
                        out.push(b);
                        dict[at] = b;
                        at = (at + 1) % 4096;
                    } else {
                        if i + 1 >= end {
                            break 'runs;
                        }
                        let reference = u16::from_be_bytes([data[i], data[i + 1]]);
                        i += 2;
                        let (offset, len) = ((reference >> 4) as usize, (reference & 0xF) as usize + 2);
                        // Ссылка на место записи — конец данных.
                        if offset == at {
                            break 'runs;
                        }
                        for k in 0..len {
                            let b = dict[(offset + k) % 4096];
                            out.push(b);
                            dict[at] = b;
                            at = (at + 1) % 4096;
                        }
                    }
                    if out.len() > MAX_BYTES {
                        return None;
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Группы, содержимое которых — не текст документа.
const SKIPPED: &[&str] = &[
    "colortbl", "stylesheet", "info", "pict", "object", "objdata", "header", "headerl", "headerr", "headerf", "footer", "footerl", "footerr", "footerf", "footnote", "generator", "xmlnstbl", "listtable",
    "listoverridetable", "rsidtbl", "themedata", "colorschememapping", "latentstyles", "datastore", "fldinst", "revtbl", "filetbl", "pgdsctbl", "template", "bkmkstart", "bkmkend",
];

#[derive(Clone, Copy)]
struct State {
    /// Группа — не текст.
    skip: bool,
    /// Внутри `\htmlrtf`: разметка для тех, кто читает RTF, в HTML её не было.
    html_rtf: bool,
    /// Таблица шрифтов: текст в ней — имена шрифтов.
    fonts: bool,
    /// Сколько знаков-замен идёт после `\uN`.
    uc: usize,
    /// Кодовая страница текущего шрифта; `None` — как у документа.
    cp: Option<u32>,
    /// Шрифт, описание которого сейчас читается в таблице шрифтов.
    font: Option<i32>,
}

struct Reader<'a> {
    src: &'a [u8],
    at: usize,
    html: bool,
    out: String,
    /// Байты в кодировке `run_cp`, ещё не переведённые в текст.
    run: Vec<u8>,
    run_cp: u32,
    doc_cp: u32,
    fonts: HashMap<i32, u32>,
    /// Первая половина пары UTF-16 из `\uN`.
    high: Option<u16>,
    /// Сколько знаков-замен после `\uN` осталось пропустить.
    skip_chars: usize,
    /// Шрифт по умолчанию (`\deffN`).
    default_font: Option<i32>,
}

impl Reader<'_> {
    fn flush(&mut self) {
        if !self.run.is_empty() {
            self.out.push_str(&codepage::decode(self.run_cp, &self.run));
            self.run.clear();
        }
    }

    fn byte(&mut self, st: &State, b: u8) {
        if self.skip_chars > 0 {
            self.skip_chars -= 1;
            return;
        }
        if st.skip || st.fonts || (self.html && st.html_rtf) {
            return;
        }
        // Шрифт не назван — действует шрифт по умолчанию, а у него набора нет — кодировка документа.
        let cp = st.cp.or_else(|| self.default_font.and_then(|n| self.fonts.get(&n).copied())).unwrap_or(self.doc_cp);
        if cp != self.run_cp {
            self.flush();
            self.run_cp = cp;
        }
        self.high = None;
        self.run.push(b);
    }

    fn text(&mut self, st: &State, s: &str) {
        if st.skip || st.fonts || (self.html && st.html_rtf) {
            return;
        }
        self.flush();
        self.out.push_str(s);
    }

    fn unicode(&mut self, st: &State, unit: u16) {
        self.skip_chars = st.uc;
        if st.skip || st.fonts || (self.html && st.html_rtf) {
            return;
        }
        self.flush();
        match (self.high.take(), unit) {
            (Some(hi), 0xDC00..=0xDFFF) => self.out.push_str(&String::from_utf16_lossy(&[hi, unit])),
            (_, 0xD800..=0xDBFF) => self.high = Some(unit),
            _ => self.out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')),
        }
    }

    /// Управляющее слово: имя и число за ним; пробел-разделитель съеден.
    fn word(&mut self) -> (String, Option<i32>) {
        let start = self.at;
        while self.src.get(self.at).is_some_and(u8::is_ascii_alphabetic) {
            self.at += 1;
        }
        let name = String::from_utf8_lossy(&self.src[start..self.at]).into_owned();
        let digits = self.at;
        if self.src.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        while self.src.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        let number = std::str::from_utf8(&self.src[digits..self.at]).ok().and_then(|n| n.parse::<i32>().ok());
        if number.is_none() {
            self.at = digits;
        }
        if self.src.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
        (name, number)
    }

    fn run(mut self) -> String {
        let mut st = State { skip: false, html_rtf: false, fonts: false, uc: 1, cp: None, font: None };
        let mut stack: Vec<State> = Vec::new();
        // Только что открылась группа: её первое слово говорит, что это за группа.
        let mut opened = false;
        // За открытием группы шло `\*`: неизвестная группа — не текст.
        let mut optional = false;
        while let Some(&b) = self.src.get(self.at) {
            self.at += 1;
            match b {
                b'{' => {
                    stack.push(st);
                    opened = true;
                    optional = false;
                    continue;
                }
                b'}' => {
                    if let Some(prev) = stack.pop() {
                        st = prev;
                    }
                }
                b'\\' => {
                    let Some(&next) = self.src.get(self.at) else { break };
                    if next.is_ascii_alphabetic() {
                        let (name, number) = self.word();
                        let first = std::mem::take(&mut opened);
                        match name.as_str() {
                            "htmltag" if first && self.html => {}
                            "fonttbl" if first => st.fonts = true,
                            "f" if st.fonts => st.font = number,
                            "fcharset" if st.fonts => {
                                if let (Some(font), Some(cp)) = (st.font, number.and_then(codepage::of_charset)) {
                                    self.fonts.insert(font, cp);
                                }
                            }
                            name if first && (SKIPPED.contains(&name) || (optional && name != "htmltag") || (name == "htmltag" && !self.html)) => st.skip = true,
                            "f" => st.cp = number.and_then(|n| self.fonts.get(&n).copied()),
                            "deff" => self.default_font = number,
                            "plain" => st.cp = None,
                            "ansicpg" => self.doc_cp = number.and_then(|n| u32::try_from(n).ok()).unwrap_or(1252),
                            "uc" => st.uc = number.and_then(|n| usize::try_from(n).ok()).unwrap_or(1),
                            "u" => {
                                if let Some(n) = number {
                                    self.unicode(&st, n as u16);
                                }
                            }
                            "htmlrtf" => st.html_rtf = number != Some(0),
                            "par" | "line" | "sect" | "page" | "row" => self.text(&st, if self.html { "\r\n" } else { "\n" }),
                            "tab" | "cell" => self.text(&st, "\t"),
                            "emdash" => self.text(&st, "\u{2014}"),
                            "endash" => self.text(&st, "\u{2013}"),
                            "lquote" => self.text(&st, "\u{2018}"),
                            "rquote" => self.text(&st, "\u{2019}"),
                            "ldblquote" => self.text(&st, "\u{201C}"),
                            "rdblquote" => self.text(&st, "\u{201D}"),
                            "bullet" => self.text(&st, "\u{2022}"),
                            "bin" => self.at = self.at.saturating_add(number.and_then(|n| usize::try_from(n).ok()).unwrap_or(0)).min(self.src.len()),
                            _ => {}
                        }
                        continue;
                    }
                    self.at += 1;
                    match next {
                        b'*' => {
                            optional = opened;
                            continue;
                        }
                        b'\'' => {
                            let hex = self.src.get(self.at..self.at + 2).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
                            self.at = (self.at + 2).min(self.src.len());
                            if let Some(value) = hex {
                                self.byte(&st, value);
                            }
                        }
                        b'\\' | b'{' | b'}' => self.byte(&st, next),
                        b'~' => self.text(&st, "\u{A0}"),
                        b'_' => self.text(&st, "-"),
                        b'\r' | b'\n' => self.text(&st, if self.html { "\r\n" } else { "\n" }),
                        _ => {}
                    }
                }
                b'\r' | b'\n' => {}
                _ => self.byte(&st, b),
            }
            opened = false;
        }
        self.flush();
        self.out
    }
}

fn read(rtf: &[u8], html: bool) -> String {
    Reader { src: rtf, at: 0, html, out: String::new(), run: Vec::new(), run_cp: 1252, doc_cp: 1252, fonts: HashMap::new(), high: None, skip_chars: 0, default_font: None }.run()
}

/// Исходный HTML письма, завёрнутого в RTF (`\fromhtml`); `None` — письмо не из HTML.
pub fn to_html(rtf: &[u8]) -> Option<String> {
    let head = &rtf[..rtf.len().min(4096)];
    head.windows(9).any(|w| w == b"\\fromhtml").then(|| read(rtf, true)).filter(|h| !h.trim().is_empty())
}

/// Текст документа RTF: абзацы — строками, ячейки таблиц — через табуляцию.
pub fn to_text(rtf: &[u8]) -> String {
    read(rtf, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_rtf_is_unpacked() {
        assert_eq!(DICTIONARY.len(), 207);
        // Примеры из описания формата (MS-OXRTFCP).
        let simple: &[u8] = &[
            0x2d, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xf1, 0xc5, 0xc7, 0xa7, 0x03, 0x00, 0x0a, 0x00, 0x72, 0x63, 0x70, 0x67, 0x31, 0x32, 0x35, 0x42, 0x32, 0x0a, 0xf3, 0x20, 0x68, 0x65, 0x6c,
            0x09, 0x00, 0x20, 0x62, 0x77, 0x05, 0xb0, 0x6c, 0x64, 0x7d, 0x0a, 0x80, 0x0f, 0xa0,
        ];
        assert_eq!(String::from_utf8(decompress(simple).unwrap()).unwrap(), "{\\rtf1\\ansi\\ansicpg1252\\pard hello world}\r\n");
        let crossing: &[u8] = &[0x1a, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xe2, 0xd4, 0x4b, 0x51, 0x41, 0x00, 0x04, 0x20, 0x57, 0x58, 0x59, 0x5a, 0x0d, 0x6e, 0x7d, 0x01, 0x0e, 0xb0];
        assert_eq!(String::from_utf8(decompress(crossing).unwrap()).unwrap(), "{\\rtf1 WXYZWXYZWXYZWXYZWXYZ}");
        // Несжатый вид.
        let mut plain = vec![0u8; 16];
        plain[..4].copy_from_slice(&(12u32 + 7).to_le_bytes());
        plain[4..8].copy_from_slice(&7u32.to_le_bytes());
        plain[8..12].copy_from_slice(b"MELA");
        plain.extend_from_slice(b"{\\rtf1}");
        assert_eq!(decompress(&plain).unwrap(), b"{\\rtf1}");
        assert!(decompress(b"not rtf at all, no").is_none());
    }

    #[test]
    fn text_of_rtf_in_russian() {
        // Кириллица тремя способами: кодовая страница документа, шрифт с набором 204 и \uN с заменой.
        let rtf = concat!(
            "{\\rtf1\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0\\fswiss\\fcharset0 Arial;}{\\f1\\fnil\\fcharset204 Tahoma;}}",
            "{\\colortbl;\\red0\\green0\\blue0;}{\\*\\generator Riched20;}",
            "\\pard\\f1 \\'cf\\'f0\\'e8\\'e2\\'e5\\'f2\\par ",
            "\\f0 Caf\\'e9 \\u1084?\\u1080?\\u1088? \\{ok\\}\\tab end\\par",
            "{\\pict\\wmetafile8 0102030405}{\\*\\unknown skipped}",
            "\\uc2 \\u8364 EUzz\\line\n",
            "a\\cell b\\cell\\row }"
        );
        assert_eq!(to_text(rtf.as_bytes()), "Привет\nCafé мир {ok}\tend\n€zz\na\tb\t\n");
        assert!(to_html(rtf.as_bytes()).is_none());
    }

    #[test]
    fn html_wrapped_in_rtf_comes_back() {
        let rtf = concat!(
            "{\\rtf1\\ansi\\ansicpg1251\\fromhtml1 \\deff0{\\fonttbl{\\f0\\fswiss\\fcharset204 Arial;}}",
            "{\\*\\htmltag19 <html>}{\\*\\htmltag34 <head>}{\\*\\htmltag241 <style>p \\{margin:0\\}</style>}{\\*\\htmltag41 </head>}",
            "{\\*\\htmltag50 <body>}\\htmlrtf {\\f0 \\htmlrtf0 {\\*\\htmltag64 <p>}\\htmlrtf {\\htmlrtf0 ",
            "\\'cf\\'f0\\'e8\\'e2\\'e5\\'f2, <b> &amp; \\u8364 ?\\htmlrtf \\par}\\htmlrtf0 {\\*\\htmltag72 </p>}",
            "{\\*\\htmltag84 <img src=\"cid:pic@x\">}{\\*\\htmltag4 \\par }\\htmlrtf }\\htmlrtf0 {\\*\\htmltag58 </body>}{\\*\\htmltag27 </html>}}"
        );
        assert_eq!(to_html(rtf.as_bytes()).unwrap(), "<html><head><style>p {margin:0}</style></head><body><p>Привет, <b> &amp; €</p><img src=\"cid:pic@x\">\r\n</body></html>");
    }
}
