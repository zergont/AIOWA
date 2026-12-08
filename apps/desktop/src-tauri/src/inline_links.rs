//! Ссылки письма для агента (docs/obkatka.md п. 53, п. 10 и 11 ТЗ).
//!
//! - **Внешние картинки** — `<img>` с адресом `http(s)`: картинки рассылок и маяки «письмо
//!   открыто». AIOWA их не скачивает (окно — только по кнопке, п. 18), агенту они отдаются списком
//!   адресов. Сервер прячет адрес картинки недоверенного отправителя в атрибут `blockedimagesrc` —
//!   такие в списке тоже есть. Список собирается по письму как оно пришло, вместе со скрытыми
//!   картинками: маяк обычно и есть скрытая картинка или картинка в один пиксель (`pixel`).
//! - **Облачные ссылки** — ссылки на файлы в OneDrive и SharePoint, на Яндекс Диске, Google Диске,
//!   в Облаке Mail.ru и Dropbox: адрес, сервис и название, если оно стоит в тексте ссылки. В тексте
//!   письма от ссылки остаются только слова, адреса там нет.

use crate::inline::{tags, unescape, Tag};
use aiowa_ai::mailtext::strip_invisible;
use aiowa_store::text::html_to_text;
use std::collections::HashSet;

/// Сколько внешних картинок и облачных ссылок перечисляется у одного письма.
pub(crate) const LISTED: usize = 30;
/// Адрес длиннее в список не идёт (считается, но не перечисляется).
const URL_CHARS: usize = 2000;
/// Предел подписи картинки и названия ссылки.
const NAME_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalImage {
    pub url: String,
    /// Замещающий текст картинки, если он есть.
    pub alt: Option<String>,
    /// Картинка в один-два пикселя или скрытая: скорее всего маяк «письмо открыто».
    pub pixel: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudLink {
    /// `onedrive`, `sharepoint`, `yandex_disk`, `google_drive`, `mailru_cloud` или `dropbox`.
    pub service: &'static str,
    pub url: String,
    /// Текст ссылки, если это не сам адрес.
    pub name: Option<String>,
}

fn is_web(url: &str) -> bool {
    let has = |scheme: &str| url.get(..scheme.len()).is_some_and(|p| p.eq_ignore_ascii_case(scheme));
    has("http://") || has("https://")
}

/// Строка в одну линию, без невидимых символов, не длиннее `NAME_CHARS`; пустая — `None`.
fn label(text: &str) -> Option<String> {
    let clean = strip_invisible(text);
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    Some(match line.char_indices().nth(NAME_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    })
}

/// Картинка в один-два пикселя или скрытая стилем.
fn tiny(tag: &Tag<'_>) -> bool {
    let px = |name: &str| tag.attr(name).and_then(|v| v.trim().trim_end_matches("px").trim().parse::<u32>().ok());
    let by_size = matches!((px("width"), px("height")), (Some(w), Some(h)) if w <= 2 && h <= 2);
    let style: String = tag.attr("style").unwrap_or_default().chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    by_size || style.contains("display:none") || style.contains("visibility:hidden") || tag.attr("hidden").is_some()
}

/// Внешние картинки письма в порядке появления, без повторов: не больше `LISTED` в списке и
/// сколько их всего. `html` — тело письма как оно пришло.
pub(crate) fn external_images(html: &str) -> (Vec<ExternalImage>, usize) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for tag in tags(html).iter().filter(|t| t.opens("img")) {
        let address = |name: &str| tag.attr(name).map(|v| unescape(v.trim()).into_owned()).filter(|v| is_web(v));
        let Some(url) = address("src").or_else(|| address("blockedimagesrc")) else { continue };
        if !seen.insert(url.clone()) {
            continue;
        }
        if out.len() < LISTED && url.chars().count() <= URL_CHARS {
            out.push(ExternalImage { alt: tag.attr("alt").and_then(|a| label(&unescape(a))), pixel: tiny(tag), url });
        }
    }
    (out, seen.len())
}

/// Сервис, в котором лежит файл по такой ссылке; `None` — это не ссылка на облачный файл.
pub(crate) fn cloud_service(link: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(link.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    // Главная страница сервиса (ссылка в подвале рассылки) — не файл.
    if parsed.path().len() <= 1 && parsed.query().is_none() {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let under = |domain: &str| host == domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.'));
    if under("1drv.ms") || under("onedrive.live.com") || under("onedrive.com") {
        Some("onedrive")
    } else if under("sharepoint.com") {
        // Личный OneDrive организации живёт на узле вида `фирма-my.sharepoint.com`.
        Some(if host.contains("-my.sharepoint.") { "onedrive" } else { "sharepoint" })
    } else if under("yadi.sk") || host.starts_with("disk.yandex.") || host.starts_with("disk.360.yandex.") {
        Some("yandex_disk")
    } else if host == "drive.google.com" || host == "docs.google.com" || host == "drive.usercontent.google.com" {
        Some("google_drive")
    } else if under("cloud.mail.ru") {
        Some("mailru_cloud")
    } else if under("dropbox.com") || under("dropboxusercontent.com") || under("db.tt") {
        Some("dropbox")
    } else {
        None
    }
}

/// Список облачных ссылок: без повторов адреса; название, найденное позже, дополняет запись.
#[derive(Default)]
struct Cloud {
    links: Vec<CloudLink>,
    total: usize,
}

impl Cloud {
    fn add(&mut self, url: &str, name: Option<String>) {
        let url = url.trim();
        let Some(service) = cloud_service(url) else { return };
        if let Some(known) = self.links.iter_mut().find(|l| l.url == url) {
            if known.name.is_none() {
                known.name = name;
            }
            return;
        }
        self.total += 1;
        if self.links.len() < LISTED && url.chars().count() <= URL_CHARS {
            self.links.push(CloudLink { service, url: url.to_string(), name });
        }
    }

    /// Адреса, написанные прямо в тексте (письмо без разметки или ссылка, не ставшая ссылкой).
    /// Обрывок адреса, который уже есть в списке целиком (текст ссылки с многоточием), не идёт.
    fn add_from_text(&mut self, text: &str) {
        let lower = text.to_ascii_lowercase();
        let mut from = 0;
        while let Some(off) = lower[from..].find("http") {
            let at = from + off;
            let rest = &text[at..];
            let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '«' | '»' | '|')).unwrap_or(rest.len());
            let url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '…']);
            from = at + end.max(4);
            if is_web(url) && !self.links.iter().any(|l| l.url.starts_with(url)) {
                self.add(url, None);
            }
        }
    }
}

/// Облачные ссылки письма: ссылки разметки (`html`, уже без скрытых блоков) и адреса, написанные
/// в тексте (`text`). Не больше `LISTED` в списке и сколько их всего.
pub(crate) fn cloud_links(html: &str, text: &str) -> (Vec<CloudLink>, usize) {
    let mut cloud = Cloud::default();
    let all = tags(html);
    for (n, tag) in all.iter().enumerate().filter(|(_, t)| t.opens("a")) {
        let Some(href) = tag.attr("href").map(|h| unescape(h.trim()).into_owned()).filter(|h| is_web(h)) else { continue };
        // Текст ссылки — до её закрывающего тега; сам адрес названием не считается.
        let inner = all[n + 1..].iter().find(|t| t.is("a")).map_or("", |close| &html[tag.end..close.start]);
        let name = label(&html_to_text(inner)).filter(|name| !is_web(name) && !name.contains("://"));
        cloud.add(&href, name);
    }
    cloud.add_from_text(text);
    (cloud.links, cloud.total)
}

/// Облачные ссылки письма без разметки.
pub(crate) fn cloud_links_in_text(text: &str) -> (Vec<CloudLink>, usize) {
    let mut cloud = Cloud::default();
    cloud.add_from_text(text);
    (cloud.links, cloud.total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_images_are_listed_once_in_order() {
        let html = r#"<p><img src="https://img.example.ru/banner.png?a=1&amp;b=2" alt=" Распродажа
            до пятницы "><img src="cid:photo@x"><img src="data:image/png;base64,AAAA">
            <img blockedImageSrc="http://track.example.ru/o.gif?u=77" width="1" height="1">
            <img src="https://img.example.ru/banner.png?a=1&amp;b=2"><IMG SRC='HTTPS://img.example.ru/logo.png' style="display: none">
            <img src="//img.example.ru/no-scheme.png"><img alt="без адреса"></p><!-- <img src="https://img.example.ru/comment.png"> -->"#;
        let (list, total) = external_images(html);
        assert_eq!(total, 3);
        assert_eq!(
            list,
            [
                ExternalImage { url: "https://img.example.ru/banner.png?a=1&b=2".into(), alt: Some("Распродажа до пятницы".into()), pixel: false },
                ExternalImage { url: "http://track.example.ru/o.gif?u=77".into(), alt: None, pixel: true },
                ExternalImage { url: "HTTPS://img.example.ru/logo.png".into(), alt: None, pixel: true },
            ]
        );
        // Больше предела: перечислены первые, посчитаны все.
        let many: String = (0..LISTED + 5).map(|n| format!(r#"<img src="https://img.example.ru/{n}.png">"#)).collect();
        let (list, total) = external_images(&many);
        assert_eq!((list.len(), total), (LISTED, LISTED + 5));
        assert_eq!(external_images("<p>Без картинок</p>"), (Vec::new(), 0));
    }

    #[test]
    fn cloud_services_by_host() {
        for (url, service) in [
            ("https://1drv.ms/x/s!AbCd", "onedrive"),
            ("https://onedrive.live.com/?id=1", "onedrive"),
            ("https://northwind-my.sharepoint.com/:x:/g/personal/file", "onedrive"),
            ("https://northwind.sharepoint.com/sites/team/doc.docx", "sharepoint"),
            ("https://disk.yandex.ru/d/AbCd", "yandex_disk"),
            ("https://disk.360.yandex.ru/i/AbCd", "yandex_disk"),
            ("https://yadi.sk/d/AbCd", "yandex_disk"),
            ("https://drive.google.com/file/d/1/view?usp=sharing", "google_drive"),
            ("HTTPS://DOCS.GOOGLE.COM/spreadsheets/d/1/edit", "google_drive"),
            ("https://cloud.mail.ru/public/AbCd/EfGh", "mailru_cloud"),
            ("https://www.dropbox.com/s/abc/file.pdf?dl=0", "dropbox"),
        ] {
            assert_eq!(cloud_service(url), Some(service), "{url}");
        }
        for not_cloud in ["https://example.ru/disk.yandex.ru/d/1", "https://notdropbox.com/s/1", "https://www.dropbox.com/", "https://disk.yandex.ru", "ftp://disk.yandex.ru/d/1", "mailto:a@cloud.mail.ru", "disk.yandex.ru/d/1", ""] {
            assert_eq!(cloud_service(not_cloud), None, "{not_cloud}");
        }
    }

    #[test]
    fn cloud_links_with_names() {
        let html = r#"<p>Чертежи: <a href="https://disk.yandex.ru/d/AbCd?a=1&amp;b=2"><b>Чертежи насоса</b>, архив</a>,
            смета — <a href="https://docs.google.com/spreadsheets/d/77/edit">https://docs.google.com/spreadsheets/d/77/…</a>,
            <a href="https://example.ru/page">сайт</a>, <a href="https://disk.yandex.ru/d/AbCd?a=1&amp;b=2"><img src="cid:x"></a>
            <a href="https://cloud.mail.ru/public/AbCd/EfGh"><img src="cid:y"></a></p>"#;
        let text = "Чертежи: Чертежи насоса, архив, смета — https://docs.google.com/spreadsheets/d/77/…, сайт. Ещё: https://www.dropbox.com/s/abc/file.pdf?dl=0.";
        let (list, total) = cloud_links(html, text);
        assert_eq!(total, 4);
        assert_eq!(
            list,
            [
                CloudLink { service: "yandex_disk", url: "https://disk.yandex.ru/d/AbCd?a=1&b=2".into(), name: Some("Чертежи насоса, архив".into()) },
                CloudLink { service: "google_drive", url: "https://docs.google.com/spreadsheets/d/77/edit".into(), name: None },
                CloudLink { service: "mailru_cloud", url: "https://cloud.mail.ru/public/AbCd/EfGh".into(), name: None },
                CloudLink { service: "dropbox", url: "https://www.dropbox.com/s/abc/file.pdf?dl=0".into(), name: None },
            ]
        );
        // Письмо без разметки: адреса из текста, знаки препинания за адресом не берутся.
        let (plain, total) = cloud_links_in_text("Файл тут (https://yadi.sk/d/AbCd), копия: https://yadi.sk/d/AbCd. А это не облако: https://example.ru/a");
        assert_eq!((plain.len(), total), (1, 1));
        assert_eq!(plain[0], CloudLink { service: "yandex_disk", url: "https://yadi.sk/d/AbCd".into(), name: None });
        assert_eq!(cloud_links("<p>Без ссылок</p>", "Без ссылок"), (Vec::new(), 0));
    }
}
