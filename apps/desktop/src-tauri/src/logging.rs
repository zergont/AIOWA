//! Журнал приложения: консоль (видна в `tauri dev`) и файл
//! `%LOCALAPPDATA%\AIOWA\logs\aiowa.ГГГГ-ММ-ДД.log` с ежедневной ротацией; хранятся последние
//! `KEEP_FILES` файлов. Дата в имени файла и метки строк — UTC (ротация `tracing-appender` и
//! таймер `fmt` по умолчанию). Уровень — `RUST_LOG`, по умолчанию `DEFAULT_FILTER`.
//!
//! Политика содержания (README, «Журналы»): в журнал не попадают темы, тексты и адреса писем,
//! имена людей, имена файлов вложений, пароли и cookies. Пишутся операции, счётчики, коды
//! ответов, длины, ключи базы (`item_pk`, `attachment_pk`), имена папок и учётная запись.
//!
//! Запись в файл синхронная: строк немного, а буфер фонового писателя потерял бы последние
//! строки при выходе процесса (выход из сессии OWA пишется в самом конце).

use std::path::PathBuf;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::{fmt, EnvFilter};

/// Сколько дневных файлов журнала хранить.
pub(crate) const KEEP_FILES: usize = 14;

/// Что пишется в журнал без `RUST_LOG`: всё от `info`, кроме библиотек разбора PDF (`pdf_extract`,
/// `lopdf`). На небрежно собранных файлах они сыплют сотнями предупреждений и ошибок о шрифтах и
/// таблицах ссылок — первый проход очереди распознавания оставил 1200 таких строк. Чем кончился
/// разбор файла, AIOWA знает сама: состояние текста вложения в базе, счётчики очереди.
const DEFAULT_FILTER: &str = "info,pdf_extract=off,lopdf=off";

/// Каталог журналов: `%LOCALAPPDATA%\AIOWA\logs`.
pub(crate) fn log_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("AIOWA").join("logs"))
}

fn file_appender(dir: &std::path::Path) -> Option<RollingFileAppender> {
    std::fs::create_dir_all(dir).ok()?;
    RollingFileAppender::builder().rotation(Rotation::DAILY).filename_prefix("aiowa").filename_suffix("log").max_log_files(KEEP_FILES).build(dir).ok()
}

/// Куда пишет консольная часть журнала.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Console {
    /// Обычный запуск: stdout (виден в `tauri dev`).
    Stdout,
    /// Режим MCP-сервера: stdout занят протоколом, журнал — в stderr.
    Stderr,
}

/// Поднять журнал. Возвращает каталог файлов, если файловый журнал открылся (иначе — только
/// консоль: приложение без журнала на диске всё равно работает).
pub(crate) fn init(console: Console) -> Option<PathBuf> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    let dir = log_dir();
    let file = dir.as_deref().and_then(file_appender);
    let opened = file.is_some();
    let file_layer = file.map(|w| fmt::layer().with_writer(w).with_ansi(false));
    let console_writer = match console {
        Console::Stdout => BoxMakeWriter::new(std::io::stdout),
        Console::Stderr => BoxMakeWriter::new(std::io::stderr),
    };
    let console_layer = fmt::layer().with_writer(console_writer).with_ansi(console == Console::Stdout);
    let _ = tracing_subscriber::registry().with(filter).with(console_layer).with(file_layer).try_init();
    dir.filter(|_| opened)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn pdf_libraries_do_not_write_to_the_log() {
        let buffer = Buffer::default();
        let sink = buffer.clone();
        let subscriber = tracing_subscriber::registry().with(EnvFilter::new(DEFAULT_FILTER)).with(fmt::layer().with_writer(move || sink.clone()).with_ansi(false));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "pdf_extract", "glyph-noise");
            tracing::error!(target: "lopdf::reader", "xref-noise");
            tracing::warn!(target: "lopdf::parser", "parser-noise");
            tracing::info!(target: "aiowa_desktop_lib::ocr_queue", "queue-pass");
            tracing::warn!(target: "aiowa_sync", "sync-warning");
            tracing::debug!(target: "aiowa_sync", "sync-debug");
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("queue-pass") && text.contains("sync-warning"), "{text}");
        for muted in ["glyph-noise", "xref-noise", "parser-noise", "sync-debug"] {
            assert!(!text.contains(muted), "{muted}: {text}");
        }
    }
}
