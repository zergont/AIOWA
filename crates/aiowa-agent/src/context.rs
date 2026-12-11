//! Контекст разговора (`docs/agent-design.md` § 7): счёт токенов, сжатие и большие результаты.
//!
//! Своего токенизатора нет: после каждого обращения сервер называет точный размер отправленного,
//! а новое оценивается по числу символов с поправкой, которая уточняется по тем же ответам.
//! Сжатие — редкое и крупное: каждая правка середины контекста сбрасывает кэш сервера модели.

use crate::db::{Db, DbResult, StoredMessage};
use crate::untrusted;
use aiowa_ai::turn::{Part, TurnMessage};
use base64::Engine as _;

/// Начальная поправка: символов на токен для русской переписки (замер А0).
pub const CHARS_PER_TOKEN: f64 = 2.9;
/// Сколько последних сообщений сжатие не трогает: результаты идущего шага и предыдущего.
const KEEP_LAST: usize = 6;
/// Результат короче этого сворачивать незачем: справка выйдет не короче.
const COLLAPSE_MIN_CHARS: usize = 900;
const HEAD_CHARS: usize = 300;
const IMAGE_GONE: &str = "[картинка убрана из контекста, чтобы освободить место; посмотреть снова — тем же вызовом]";

/// Сведения о результате инструмента, который лежит в сообщении.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultRef {
    pub id: i64,
    pub tool: String,
    pub args: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub db_id: i64,
    pub message: TurnMessage,
    pub result: Option<ResultRef>,
    pub collapsed: bool,
}

/// Что сделало сжатие.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compressed {
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub images_dropped: usize,
    pub results_collapsed: usize,
}

pub(crate) struct Context {
    pub entries: Vec<Entry>,
    /// Символы системного промпта и описаний инструментов: идут в каждом запросе.
    pub fixed_chars: usize,
    pub chars_per_token: f64,
}

/// Размер картинки в пикселях по заголовку PNG или JPEG.
fn image_size(data: &str) -> Option<(u32, u32)> {
    let head: String = data.chars().filter(|c| !c.is_whitespace()).take(40_000).collect();
    let head = &head[..head.len() - head.len() % 4];
    let bytes = base64::engine::general_purpose::STANDARD.decode(head).or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(head.trim_end_matches('='))).ok()?;
    let be = |at: usize, n: usize| bytes.get(at..at + n).map(|b| b.iter().fold(0u32, |acc, x| (acc << 8) | u32::from(*x)));
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be(16, 4)?, be(20, 4)?));
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut at = 2;
        while at + 9 < bytes.len() {
            if bytes[at] != 0xFF {
                at += 1;
                continue;
            }
            let marker = bytes[at + 1];
            // SOF0..SOF15, кроме DHT (C4), JPG (C8) и DAC (CC): высота и ширина кадра.
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                return Some((be(at + 7, 2)?, be(at + 5, 2)?));
            }
            if (0xD0..=0xD9).contains(&marker) || marker == 0x01 || marker == 0xFF {
                at += 2;
                continue;
            }
            at += 2 + be(at + 2, 2)? as usize;
        }
    }
    None
}

/// Оценка картинки в токенах: около токена на тысячу пикселей (замер А0: 900×470 — 420 токенов,
/// 900×1000 — 880); размер неизвестен — как у страницы.
pub fn image_tokens(data: &str) -> usize {
    match image_size(data) {
        Some((w, h)) => ((u64::from(w) * u64::from(h)) / 1000).clamp(100, 3000) as usize,
        None => 1000,
    }
}

fn parts_text_chars(parts: &[Part]) -> usize {
    parts.iter().map(|p| if let Part::Text { text } = p { text.chars().count() } else { 0 }).sum()
}

fn parts_image_tokens(parts: &[Part]) -> usize {
    parts.iter().map(|p| if let Part::Image { data, .. } = p { image_tokens(data) } else { 0 }).sum()
}

/// Символы текста сообщения и оценка его картинок в токенах.
pub(crate) fn message_size(m: &TurnMessage) -> (usize, usize) {
    match m {
        TurnMessage::User { parts } => (parts_text_chars(parts), parts_image_tokens(parts)),
        TurnMessage::Assistant(a) => {
            let text = match &a.native {
                Some(native) => native.content.to_string().chars().count(),
                None => a.text.chars().count() + a.calls.iter().map(|c| c.name.len() + c.arguments.chars().count() + 20).sum::<usize>(),
            };
            (text, 0)
        }
        TurnMessage::Tool(r) => (parts_text_chars(&r.parts) + 20, parts_image_tokens(&r.parts)),
    }
}

impl Context {
    pub(crate) fn new(fixed_chars: usize) -> Self {
        Self { entries: Vec::new(), fixed_chars, chars_per_token: CHARS_PER_TOKEN }
    }

    /// Разговор из базы. Вызовы без результата (ход оборвался между ответом модели и записью
    /// результатов) получают результат-заглушку: без него сервер модели историю не примет.
    pub(crate) fn load(fixed_chars: usize, stored: Vec<StoredMessage>, db: &Db, conversation: i64) -> DbResult<Self> {
        let mut ctx = Self::new(fixed_chars);
        let mut waiting: Vec<(String, String)> = Vec::new();
        for s in stored {
            if !matches!(s.message, TurnMessage::Tool(_)) {
                ctx.close_dangling(&mut waiting, db, conversation)?;
            }
            match &s.message {
                TurnMessage::Assistant(a) => waiting = a.calls.iter().map(|c| (c.id.clone(), c.name.clone())).collect(),
                TurnMessage::Tool(r) => waiting.retain(|(id, _)| *id != r.call_id),
                TurnMessage::User { .. } => {}
            }
            let result = match s.result_id {
                Some(id) => db.result_get(conversation, id)?.map(|r| ResultRef { id, tool: r.tool, args: r.args }),
                None => None,
            };
            ctx.entries.push(Entry { db_id: s.id, message: s.message, result, collapsed: s.collapsed });
        }
        ctx.close_dangling(&mut waiting, db, conversation)?;
        Ok(ctx)
    }

    fn close_dangling(&mut self, waiting: &mut Vec<(String, String)>, db: &Db, conversation: i64) -> DbResult<()> {
        for (call_id, name) in waiting.drain(..) {
            let message = TurnMessage::Tool(aiowa_ai::turn::ToolResult { call_id, name, parts: vec![Part::text("Вызов не выполнен: ход был прерван до его выполнения.")], is_error: true });
            let db_id = db.message_add(conversation, "tool", &message, None)?;
            self.entries.push(Entry { db_id, message, result: None, collapsed: false });
        }
        Ok(())
    }

    pub(crate) fn messages(&self) -> Vec<TurnMessage> {
        self.entries.iter().map(|e| e.message.clone()).collect()
    }

    fn sizes(&self) -> (usize, usize) {
        self.entries.iter().map(|e| message_size(&e.message)).fold((self.fixed_chars, 0), |(c, i), (mc, mi)| (c + mc, i + mi))
    }

    /// Оценка размера следующего запроса в токенах.
    pub(crate) fn estimate_tokens(&self) -> usize {
        let (chars, images) = self.sizes();
        (chars as f64 / self.chars_per_token) as usize + images
    }

    pub(crate) fn chars_of_tokens(&self, tokens: usize) -> usize {
        (tokens as f64 * self.chars_per_token) as usize
    }

    /// Уточнить поправку: сервер назвал точный размер запроса, составленного из нынешнего контекста.
    pub(crate) fn learn(&mut self, input_tokens: u64) {
        let (chars, images) = self.sizes();
        let text_tokens = (input_tokens as usize).saturating_sub(images);
        if text_tokens < 500 || chars < 1500 {
            return;
        }
        let observed = chars as f64 / text_tokens as f64;
        self.chars_per_token = (0.5 * self.chars_per_token + 0.5 * observed).clamp(1.5, 6.0);
    }

    /// Сжать контекст, если он больше `at` окна: сначала уходят картинки старых результатов, затем
    /// сами старые результаты заменяются справкой — пока оценка не опустится до `to` окна.
    pub(crate) fn compress(&mut self, window: usize, at: f64, to: f64, db: &Db) -> DbResult<Option<Compressed>> {
        let before = self.estimate_tokens();
        if (before as f64) <= window as f64 * at {
            return Ok(None);
        }
        let target = (window as f64 * to) as usize;
        let old = self.entries.len().saturating_sub(KEEP_LAST);
        let (mut images_dropped, mut results_collapsed) = (0, 0);
        for i in 0..old {
            if self.estimate_tokens() <= target {
                break;
            }
            let entry = &mut self.entries[i];
            let TurnMessage::Tool(r) = &mut entry.message else { continue };
            let images = r.parts.iter().filter(|p| matches!(p, Part::Image { .. })).count();
            if images == 0 {
                continue;
            }
            r.parts.retain(|p| matches!(p, Part::Text { .. }));
            r.parts.push(Part::text(IMAGE_GONE));
            images_dropped += images;
            db.message_collapse(entry.db_id, &entry.message)?;
        }
        for i in 0..old {
            if self.estimate_tokens() <= target {
                break;
            }
            let entry = &mut self.entries[i];
            if entry.collapsed {
                continue;
            }
            let (TurnMessage::Tool(r), Some(result)) = (&mut entry.message, &entry.result) else { continue };
            let chars = parts_text_chars(&r.parts);
            if r.is_error || chars < COLLAPSE_MIN_CHARS {
                continue;
            }
            r.parts = vec![Part::text(stub(result, chars, &r.parts))];
            entry.collapsed = true;
            results_collapsed += 1;
            db.message_collapse(entry.db_id, &entry.message)?;
        }
        if images_dropped == 0 && results_collapsed == 0 {
            return Ok(None);
        }
        Ok(Some(Compressed { before_tokens: before, after_tokens: self.estimate_tokens(), images_dropped, results_collapsed }))
    }
}

/// Текст данных внутри недоверенного блока, без меток.
fn inner_text(parts: &[Part]) -> String {
    let text: String = parts.iter().filter_map(|p| if let Part::Text { text } = p { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
    let open = format!("<{}", untrusted::TAG);
    match text.find(&open).and_then(|a| text[a..].find('\n').map(|n| a + n + 1)) {
        Some(start) => {
            let end = text.rfind(&format!("</{}>", untrusted::TAG)).filter(|e| *e >= start).unwrap_or(text.len());
            text[start..end].to_string()
        }
        None => text,
    }
}

/// Справка вместо старого результата: какой вызов, размер, начало текста, номер для `read_result`.
fn stub(result: &ResultRef, chars: usize, parts: &[Part]) -> String {
    let head: String = inner_text(parts).chars().take(HEAD_CHARS).collect();
    format!(
        "[AIOWA] Результат свёрнут, чтобы освободить место в контексте: вызов {} {}, {} символов. Полный текст — read_result с result_id={}. Начало:\n{}",
        result.tool,
        result.args,
        chars,
        result.id,
        untrusted::wrap("mail", result.id, &format!("{head}…"))
    )
}

/// Результат, который не помещается в предел: показанная часть и сколько символов всего.
/// `None` — помещается целиком.
pub(crate) fn fit(text: &str, max_chars: usize) -> Option<(String, usize)> {
    let total = text.chars().count();
    if total <= max_chars {
        return None;
    }
    Some((text.chars().take(max_chars * 3 / 4).collect(), total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiowa_ai::turn::ToolResult;

    /// PNG 900×470: только заголовок, остальное для размера не нужно.
    fn png(w: u32, h: u32) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(w.to_be_bytes());
        bytes.extend(h.to_be_bytes());
        bytes.extend([8, 2, 0, 0, 0, 1, 2, 3, 4]);
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn jpeg(w: u16, h: u16) -> String {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 1, 2, 0xFF, 0xDB, 0, 5, 1, 2, 3, 0xFF, 0xC0, 0, 11, 8];
        bytes.extend(h.to_be_bytes());
        bytes.extend(w.to_be_bytes());
        bytes.extend([3, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn image_tokens_follow_size() {
        assert_eq!(image_size(&png(900, 470)), Some((900, 470)));
        assert_eq!(image_tokens(&png(900, 470)), 423);
        assert_eq!(image_size(&jpeg(1600, 1130)), Some((1600, 1130)));
        assert_eq!(image_tokens(&jpeg(1600, 1130)), 1808);
        assert_eq!(image_tokens(&png(10, 10)), 100, "нижняя граница");
        assert_eq!(image_tokens("не картинка"), 1000, "размер неизвестен");
    }

    fn tool_entry(db: &Db, conversation: i64, n: usize, text: &str, image: bool) -> Entry {
        let id = db.result_add(conversation, "get_message", &format!("{{\"message_id\":{n}}}"), text, &[], false).expect("результат");
        let mut parts = vec![Part::text(untrusted::wrap("mail", id, text))];
        if image {
            parts.push(Part::image("image/png", png(900, 1000)));
        }
        let message = TurnMessage::Tool(ToolResult { call_id: format!("c{n}"), name: "get_message".into(), parts, is_error: false });
        let db_id = db.message_add(conversation, "tool", &message, Some(id)).expect("сообщение");
        Entry { db_id, message, result: Some(ResultRef { id, tool: "get_message".into(), args: format!("{{\"message_id\":{n}}}") }), collapsed: false }
    }

    #[test]
    fn compress_drops_images_then_collapses_old_results() {
        let db = Db::open_in_memory().expect("база");
        let c = db.conversation_new("").expect("разговор");
        let mut ctx = Context::new(2900);
        // 12 результатов по 5800 символов (около 2000 токенов), у первых двух — картинки.
        for n in 0..12 {
            ctx.entries.push(tool_entry(&db, c, n, &format!("письмо {n} {}", "я".repeat(5790)), n < 2));
        }
        let before = ctx.estimate_tokens();
        assert!((26_000..27_500).contains(&before), "оценка до сжатия: {before}");
        assert_eq!(ctx.compress(40_000, 0.7, 0.4, &db).expect("сжатие"), None, "до порога контекст не трогается");
        let done = ctx.compress(30_000, 0.7, 0.4, &db).expect("сжатие").expect("сжато");
        assert_eq!(done.images_dropped, 2);
        // Шесть последних результатов (по 2000 токенов) сжатие не трогает, поэтому до 40% окна
        // здесь не дойти: свёрнуто всё, что можно.
        assert!(done.after_tokens < 15_000, "после сжатия: {done:?}");
        assert_eq!(done.results_collapsed, 6, "свёрнуты только старые: {done:?}");
        // Последние шесть сообщений не тронуты.
        for e in &ctx.entries[6..] {
            assert!(!e.collapsed);
        }
        let TurnMessage::Tool(first) = &ctx.entries[0].message else { panic!("результат") };
        let Part::Text { text } = &first.parts[0] else { panic!("текст") };
        assert!(text.contains("read_result с result_id=1") && text.contains("get_message {\"message_id\":0}") && text.contains("письмо 0"), "{text}");
        assert_eq!(text.matches("</untrusted>").count(), 1, "начало текста осталось в недоверенном блоке");
        assert_eq!(first.parts.len(), 1, "картинка ушла");
        // В базе сообщение тоже свёрнуто, а полный результат на месте.
        let stored = db.messages(c).expect("сообщения");
        assert!(stored[0].collapsed && !stored[11].collapsed);
        assert_eq!(db.result_get(c, 1).expect("результат").expect("есть").text.chars().count(), 5799);
    }

    #[test]
    fn learn_adjusts_ratio() {
        let mut ctx = Context::new(29_000);
        assert_eq!(ctx.estimate_tokens(), 10_000);
        ctx.learn(14_500); // на деле 2 символа на токен
        assert!((ctx.chars_per_token - 2.45).abs() < 0.01);
        ctx.learn(100); // слишком мало, чтобы судить
        assert!((ctx.chars_per_token - 2.45).abs() < 0.01);
    }

    #[test]
    fn dangling_calls_get_stub_results() {
        use aiowa_ai::turn::{AssistantMessage, ToolCall};
        let db = Db::open_in_memory().expect("база");
        let c = db.conversation_new("").expect("разговор");
        db.message_add(c, "user", &TurnMessage::user("найди"), None).expect("сообщение");
        let calls = vec![ToolCall { id: "a".into(), name: "search_mail".into(), arguments: "{}".into() }, ToolCall { id: "b".into(), name: "get_message".into(), arguments: "{}".into() }];
        db.message_add(c, "assistant", &TurnMessage::Assistant(AssistantMessage { calls, ..Default::default() }), None).expect("сообщение");
        db.message_add(c, "tool", &TurnMessage::Tool(ToolResult { call_id: "a".into(), name: "search_mail".into(), parts: vec![Part::text("ок")], is_error: false }), None).expect("сообщение");
        let ctx = Context::load(0, db.messages(c).expect("сообщения"), &db, c).expect("контекст");
        assert_eq!(ctx.entries.len(), 4);
        let TurnMessage::Tool(last) = &ctx.entries[3].message else { panic!("результат") };
        assert_eq!((last.call_id.as_str(), last.is_error), ("b", true));
        assert_eq!(db.messages(c).expect("сообщения").len(), 4, "заглушка записана в базу");
    }

    #[test]
    fn fit_cuts_long_text() {
        assert_eq!(fit("короткий", 100), None);
        let (shown, total) = fit(&"я".repeat(1000), 400).expect("длинный");
        assert_eq!((shown.chars().count(), total), (300, 1000));
    }
}
