//! Поиск в сети через свой сервер моделей (`docs/agent-design.md` § 5): у шлюза автора рядом с
//! моделями стоит поиск — `POST {сервер}/v1/search` с телом `{"query": "…", "pages": N}`. Сервер
//! сам ходит в поисковик, читает первые `pages` страниц и возвращает находки: адрес, заголовок,
//! фрагмент из выдачи и выдержку со страницы.
//!
//! Запрос сюда приходит уже проверенным фильтром исходящего (`aiowa-agent`, `web.rs`): этот модуль
//! только отправляет его и разбирает ответ. В журнал обращений к моделям поиск не пишется — запрос
//! записан в журнале агента.

use crate::{headers, race, read_json, status_error, AiError, Cancel, Gateway, Place, Profile, ProviderKind};
use reqwest::header::CONTENT_TYPE;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;
use tracing::{debug, info};
use url::Url;

/// Сколько сервер ищет и читает страницы самое большее.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(90);
/// Сколько страниц сервер читает целиком; от остальных находок остаётся фрагмент из выдачи.
pub const SEARCH_PAGES: u8 = 3;

/// Находка поиска.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchItem {
    pub n: usize,
    pub title: String,
    pub url: String,
    /// Выдержка со страницы, а если страницу сервер не читал — фрагмент из выдачи.
    pub text: String,
}

/// Адрес поиска своего сервера по подключению к модели: тот же сервер, путь `/v1/search`.
/// У облачного подключения своего поиска нет.
pub fn default_url(profile: &Profile) -> Option<Url> {
    if profile.kind != ProviderKind::OpenAi || profile.place() == Place::Cloud {
        return None;
    }
    let mut url = profile.api_base().ok()?;
    url.set_path("/v1/search");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

/// Тот же ли это сервер (схема, имя, порт): ключ подключения уходит только на свой сервер.
pub fn same_server(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

fn text_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string()
}

/// Разбор ответа поиска.
pub fn parse(v: &Value) -> Result<Vec<SearchItem>, AiError> {
    let items = v.get("items").and_then(Value::as_array);
    let error = text_of(v, "error");
    let Some(items) = items else {
        return Err(if error.is_empty() { AiError::Protocol("в ответе поиска нет находок — проверьте адрес поиска".into()) } else { AiError::Server { status: 0, message: error } });
    };
    if items.is_empty() && !error.is_empty() {
        return Err(AiError::Server { status: 0, message: error });
    }
    Ok(items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let url = text_of(item, "url");
            let (excerpt, snippet) = (text_of(item, "excerpt"), text_of(item, "snippet"));
            let text = if excerpt.is_empty() { snippet } else { excerpt };
            if url.is_empty() && text.is_empty() {
                return None;
            }
            Some(SearchItem { n: item.get("n").and_then(Value::as_u64).map_or(i + 1, |n| n as usize), title: text_of(item, "title"), url, text })
        })
        .collect())
}

impl Gateway {
    /// Поиск в сети через свой сервер. `key` — ключ подключения, если поиск стоит на том же сервере.
    pub async fn search(&self, url: &Url, key: Option<&SecretString>, query: &str, cancel: &Cancel) -> Result<Vec<SearchItem>, AiError> {
        let started = std::time::Instant::now();
        let body = json!({ "query": query, "pages": SEARCH_PAGES });
        let req = self.client.post(url.clone()).headers(headers(ProviderKind::OpenAi, key)?).header(CONTENT_TYPE, "application/json").body(body.to_string());
        let resp = race(cancel, SEARCH_TIMEOUT, req.send()).await?;
        if !resp.status().is_success() {
            let e = status_error(resp, ProviderKind::OpenAi, cancel).await;
            debug!(code = e.code(), "поиск в сети: сервер отказал");
            return Err(e);
        }
        let found = parse(&read_json(resp, SEARCH_TIMEOUT, cancel).await?)?;
        // Сам запрос в журнал программы не пишется: в нём слова владельца.
        info!(found = found.len(), ms = started.elapsed().as_millis() as u64, "поиск в сети: ответ получен");
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(base: &str, kind: ProviderKind) -> Profile {
        Profile { id: "p".into(), name: "Свой".into(), kind, base_url: base.into(), model: "m".into(), timeout_s: 60, own_server: false, extra: String::new() }
    }

    #[test]
    fn search_lives_at_the_root_of_the_own_server() {
        let own = profile("http://192.168.0.10:4000/src/tag/v1", ProviderKind::OpenAi);
        assert_eq!(default_url(&own).map(String::from), Some("http://192.168.0.10:4000/v1/search".to_string()));
        assert_eq!(default_url(&profile("http://localhost:8080/v1", ProviderKind::OpenAi)).map(String::from), Some("http://localhost:8080/v1/search".to_string()));
        // У облака своего поиска нет.
        assert_eq!(default_url(&profile("https://api.openai.com/v1", ProviderKind::OpenAi)), None);
        assert_eq!(default_url(&profile("", ProviderKind::Anthropic)), None);
        let url = |s: &str| Url::parse(s).expect("адрес");
        assert!(same_server(&url("http://192.168.0.10:4000/v1/search"), &url("http://192.168.0.10:4000/src/tag/v1")));
        assert!(!same_server(&url("http://192.168.0.10:4000/v1/search"), &url("http://192.168.0.10:5000/v1")));
        assert!(!same_server(&url("https://search.example/v1/search"), &url("http://192.168.0.10:4000/v1")));
    }

    #[test]
    fn answer_is_parsed_into_hits() {
        let v = json!({ "query": "ставка", "error": null, "items": [
            { "n": 1, "url": "https://cbr.example/", "title": " Ключевая ставка ", "snippet": "фрагмент", "excerpt": "выдержка со страницы", "page_error": null },
            { "n": 2, "url": "https://news.example/", "title": "Новости", "snippet": "только фрагмент", "excerpt": "", "page_error": "timeout" },
            { "url": "", "title": "пусто", "snippet": "", "excerpt": "" }
        ] });
        let hits = parse(&v).expect("находки");
        assert_eq!(hits.iter().map(|h| (h.n, h.title.as_str(), h.text.as_str())).collect::<Vec<_>>(), vec![(1, "Ключевая ставка", "выдержка со страницы"), (2, "Новости", "только фрагмент")]);
        assert_eq!(parse(&json!({ "items": [] })).expect("пусто"), Vec::new());
        assert!(matches!(parse(&json!({ "items": [], "error": "поисковик недоступен" })), Err(AiError::Server { message, .. }) if message == "поисковик недоступен"));
        assert!(matches!(parse(&json!({ "error": { "message": "query required" } })), Err(AiError::Protocol(_))));
    }
}
