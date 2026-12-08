//! Таблицы письма для агента (docs/obkatka.md п. 53, п. 7 ТЗ): таблица с данными — вставка из Excel,
//! перечень позиций, сравнение цен — идёт в тексте письма таблицей Markdown, строка к строке и
//! столбец к столбцу. Раньше ячейки склеивались через пробел, и по тексту нельзя было понять, где
//! кончается один столбец и начинается другой.
//!
//! Таблицами в письмах делают и вёрстку: рассылки, шапки, подписи. Такая таблица остаётся текстом,
//! как раньше. Таблица с данными — это таблица без вложенных таблиц, в которой после отбрасывания
//! пустых строк и столбцов не меньше двух строк и двух столбцов, хотя бы в двух строках заполнено
//! больше одной ячейки, а ячейки в основном короткие: в ячейку вёрстки кладут абзацы, и когда
//! абзацев (`CELL_CHARS`) больше четверти заполненных ячеек — это текст в колонках, а не данные.
//! Одна длинная ячейка таблицу не портит: так выглядит столбец «Примечание».

use crate::inline::{escape_html, tags};
use aiowa_ai::mailtext::strip_invisible;
use aiowa_store::text::html_to_text;
use std::borrow::Cow;

/// Ячейка длиннее — абзац текста.
const CELL_CHARS: usize = 300;
/// Таблица шире не читается строкой текста.
const MAX_COLUMNS: usize = 60;
/// Предел для `colspan` и `rowspan`: больше — ошибка разметки.
const MAX_SPAN: usize = 60;

/// Ячейка: где её содержимое в HTML и сколько столбцов и строк она занимает.
struct Cell {
    start: usize,
    end: usize,
    colspan: usize,
    rowspan: usize,
}

/// Таблица, пока идёт её разбор.
#[derive(Default)]
struct Build {
    /// Начало тега `<table>`.
    start: usize,
    /// Внутри есть другая таблица: это вёрстка.
    nested: bool,
    rows: Vec<Vec<Cell>>,
    row_open: bool,
    /// Открытая ячейка: начало содержимого и размеры.
    cell: Option<(usize, usize, usize)>,
    caption_start: Option<usize>,
    caption: Option<(usize, usize)>,
}

impl Build {
    fn close_cell(&mut self, at: usize) {
        if let Some((start, colspan, rowspan)) = self.cell.take()
            && let Some(row) = self.rows.last_mut()
        {
            row.push(Cell { start, end: at, colspan, rowspan });
        }
    }
}

/// Текст ячейки в одну строку.
fn cell_text(html: &str) -> String {
    let text = strip_invisible(&html_to_text(html));
    text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Почему таблица без вложенных таблиц не стала таблицей в тексте.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Layout {
    /// Меньше двух строк или двух столбцов.
    Small,
    /// Заполнено не больше одной ячейки в строке: текст разложен по сетке.
    Sparse,
    /// Абзацы текста больше чем в четверти заполненных ячеек: текст в колонках.
    LongCell,
    /// Столбцов больше, чем читается в строке.
    Wide,
}

/// Сетка таблицы: тексты ячеек по строкам и столбцам, без пустых строк и столбцов (отступы Excel
/// и вёрстки). Ячейка с `colspan` занимает столбцы пустыми ячейками справа, с `rowspan` — снизу.
fn grid(html: &str, table: &Build) -> Result<Vec<Vec<String>>, Layout> {
    let mut grid: Vec<Vec<String>> = Vec::new();
    let mut held: Vec<usize> = Vec::new();
    for row in table.rows.iter().filter(|r| !r.is_empty()) {
        let mut line: Vec<String> = Vec::new();
        for cell in row {
            while held.get(line.len()).is_some_and(|left| *left > 0) {
                held[line.len()] -= 1;
                line.push(String::new());
            }
            let text = cell_text(&html[cell.start..cell.end]);
            for k in 0..cell.colspan {
                let column = line.len();
                if held.len() <= column {
                    held.resize(column + 1, 0);
                }
                held[column] = cell.rowspan - 1;
                line.push(if k == 0 { text.clone() } else { String::new() });
            }
            if line.len() > MAX_COLUMNS {
                return Err(Layout::Wide);
            }
        }
        // Справа от последней ячейки строки — столбцы, занятые ячейками сверху.
        let filled = line.len();
        for (column, left) in held.iter_mut().enumerate().skip(filled) {
            if *left > 0 {
                *left -= 1;
                line.resize(column + 1, String::new());
            }
        }
        grid.push(line);
    }
    let width = grid.iter().map(Vec::len).max().unwrap_or(0);
    grid.retain(|line| line.iter().any(|c| !c.is_empty()));
    let keep: Vec<usize> = (0..width).filter(|&c| grid.iter().any(|line| line.get(c).is_some_and(|cell| !cell.is_empty()))).collect();
    Ok(grid.into_iter().map(|mut line| keep.iter().map(|&c| line.get_mut(c).map(std::mem::take).unwrap_or_default()).collect()).collect())
}

/// Форма таблицы после отбрасывания пустых строк и столбцов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub rows: usize,
    pub columns: usize,
    /// Заполненных ячеек.
    pub filled: usize,
    /// Из них длиннее `CELL_CHARS`.
    pub long: usize,
    /// Строк, где заполнено больше одной ячейки.
    pub filled_rows: usize,
}

fn shape(grid: &[Vec<String>]) -> Shape {
    let cells = || grid.iter().flatten().filter(|c| !c.is_empty());
    Shape {
        rows: grid.len(),
        columns: grid.first().map_or(0, Vec::len),
        filled: cells().count(),
        long: cells().filter(|c| c.chars().count() > CELL_CHARS).count(),
        filled_rows: grid.iter().filter(|line| line.iter().filter(|c| !c.is_empty()).count() >= 2).count(),
    }
}

/// Таблица с данными или вёрстка.
fn judge(shape: Shape) -> Result<(), Layout> {
    if shape.rows < 2 || shape.columns < 2 {
        Err(Layout::Small)
    } else if shape.filled_rows < 2 {
        Err(Layout::Sparse)
    } else if shape.long * 4 > shape.filled {
        Err(Layout::LongCell)
    } else {
        Ok(())
    }
}

/// Строки таблицы Markdown; перед ними — подпись таблицы, если она есть.
fn render(grid: &[Vec<String>], caption: Option<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(grid.len() + 2);
    out.extend(caption.filter(|c| !c.is_empty()));
    for (n, line) in grid.iter().enumerate() {
        let cells: Vec<String> = line.iter().map(|c| c.replace('|', "\\|")).collect();
        out.push(format!("| {} |", cells.join(" | ")));
        if n == 0 {
            out.push(format!("|{}", " --- |".repeat(line.len())));
        }
    }
    out
}

/// Таблица письма без вложенных таблиц.
pub(crate) struct Leaf {
    /// Место в HTML: от `<table` до конца `</table>`.
    pub start: usize,
    pub end: usize,
    /// Форма, для подсчётов на настоящей почте; `None` — таблица шире `MAX_COLUMNS`.
    #[cfg(test)]
    pub shape: Option<Shape>,
    /// Строки Markdown — или причина, по которой таблица осталась текстом.
    pub lines: Result<Vec<String>, Layout>,
}

fn leaf(html: &str, table: &Build, end: usize) -> Leaf {
    let grid = grid(html, table);
    Leaf {
        start: table.start,
        end,
        #[cfg(test)]
        shape: grid.as_ref().ok().map(|grid| shape(grid)),
        lines: grid.and_then(|grid| {
            judge(shape(&grid))?;
            Ok(render(&grid, table.caption.map(|(start, end)| cell_text(&html[start..end]))))
        }),
    }
}

/// Таблицы письма без вложенных таблиц, по порядку.
pub(crate) fn leaf_tables(html: &str) -> Vec<Leaf> {
    let mut stack: Vec<Build> = Vec::new();
    let mut found = Vec::new();
    for tag in tags(html) {
        if tag.opens("table") {
            if let Some(outer) = stack.last_mut() {
                outer.nested = true;
            }
            stack.push(Build { start: tag.start, ..Default::default() });
            continue;
        }
        let Some(table) = stack.last_mut() else { continue };
        if tag.closes("table") {
            table.close_cell(tag.start);
            if let Some(done) = stack.pop()
                && !done.nested
            {
                found.push(leaf(html, &done, tag.end));
            }
        } else if tag.opens("tr") {
            table.close_cell(tag.start);
            table.rows.push(Vec::new());
            table.row_open = true;
        } else if tag.closes("tr") {
            table.close_cell(tag.start);
            table.row_open = false;
        } else if tag.opens("td") || tag.opens("th") {
            table.close_cell(tag.start);
            if !table.row_open {
                table.rows.push(Vec::new());
                table.row_open = true;
            }
            let span = |name: &str| tag.attr(name).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, MAX_SPAN);
            table.cell = Some((tag.end, span("colspan"), span("rowspan")));
        } else if tag.closes("td") || tag.closes("th") {
            table.close_cell(tag.start);
        } else if tag.opens("caption") {
            table.caption_start = Some(tag.end);
        } else if tag.closes("caption")
            && let Some(start) = table.caption_start.take()
        {
            table.caption = Some((start, tag.start));
        }
    }
    found
}

/// HTML письма, в котором таблицы с данными заменены строками таблицы Markdown (каждая строка —
/// свой блок, чтобы `html_to_text` оставил её отдельной строкой). Остальное — как было.
pub(crate) fn to_markdown(html: &str) -> Cow<'_, str> {
    let found: Vec<(usize, usize, Vec<String>)> = leaf_tables(html).into_iter().filter_map(|leaf| Some((leaf.start, leaf.end, leaf.lines.ok()?))).collect();
    if found.is_empty() {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    for (start, end, lines) in found {
        out.push_str(&html[at..start]);
        for line in lines {
            out.push_str("<div>");
            out.push_str(&escape_html(&line));
            out.push_str("</div>");
        }
        at = end;
    }
    out.push_str(&html[at..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(html: &str) -> String {
        html_to_text(&to_markdown(html))
    }

    #[test]
    fn data_table_becomes_markdown() {
        // Так вставку из Excel оформляет Outlook: абзацы в ячейках, пустые ячейки с неразрывным пробелом.
        let html = "<p>Цены на декабрь:</p><table border=0 cellspacing=0><tbody>\
            <tr><td><p class=MsoNormal><b>Позиция</b></p></td><td><p>Кол-во</p></td><td><p>Цена, руб.</p></td></tr>\
            <tr><td><p>Насос <span>НМ-50</span></p></td><td><p>2</p></td><td><p>14&nbsp;500</p></td></tr>\
            <tr><td><p>Фильтр</p></td><td><p>&nbsp;</p></td><td><p>900</p></td></tr>\
            </tbody></table><p>С уважением</p>";
        assert_eq!(text(html), "Цены на декабрь:\n| Позиция | Кол-во | Цена, руб. |\n| --- | --- | --- |\n| Насос НМ-50 | 2 | 14 500 |\n| Фильтр | | 900 |\nС уважением");
    }

    #[test]
    fn layout_tables_stay_text() {
        // Вложенные таблицы — вёрстка рассылки: внешняя остаётся текстом, внутренняя с данными — таблицей.
        let nested = "<table><tr><td>Шапка рассылки</td><td><table><tr><th>Тариф</th><th>Цена</th></tr><tr><td>Базовый</td><td>100</td></tr></table></td></tr><tr><td>Подвал</td><td>Отписаться</td></tr></table>";
        assert_eq!(text(nested), "Шапка рассылки\n| Тариф | Цена |\n| --- | --- |\n| Базовый | 100 |\nПодвал Отписаться");
        // Один столбец, одна строка, подпись «логотип слева, текст справа» — не данные.
        for layout in [
            "<table><tr><td>Первая</td></tr><tr><td>Вторая</td></tr></table>",
            "<table><tr><td>Логотип</td><td>Иван Иванов, инженер</td></tr></table>",
            "<table><tr><td>Логотип</td><td></td></tr><tr><td></td><td>Телефон</td></tr></table>",
        ] {
            assert!(matches!(to_markdown(layout), Cow::Borrowed(_)), "{layout}");
        }
        // Абзацы текста в двух колонках — вёрстка.
        let paragraph = "Длинный абзац. ".repeat(30);
        let long = format!("<table><tr><td>{paragraph}</td><td>Справа</td></tr><tr><td>{paragraph}</td><td>Текст</td></tr></table>");
        assert!(matches!(to_markdown(&long), Cow::Borrowed(_)));
        // А одна длинная ячейка — столбец «Примечание» в таблице с данными.
        let remark = format!("<table><tr><td>Узел</td><td>Срок</td><td>Примечание</td></tr><tr><td>Насос</td><td>май</td><td>{paragraph}</td></tr><tr><td>Фильтр</td><td>июнь</td><td>нет</td></tr></table>");
        assert_eq!(text(&remark), format!("| Узел | Срок | Примечание |\n| --- | --- | --- |\n| Насос | май | {} |\n| Фильтр | июнь | нет |", paragraph.trim()));
        // Таблица в комментарии (запасная разметка Outlook) и незакрытая таблица не трогаются.
        for odd in ["<!--[if mso]><table><tr><td>а</td><td>б</td></tr><tr><td>в</td><td>г</td></tr></table><![endif]--><p>Текст</p>", "<table><tr><td>а</td><td>б</td></tr><tr><td>в</td><td>г</td></tr>"] {
            assert!(matches!(to_markdown(odd), Cow::Borrowed(_)), "{odd}");
        }
    }

    #[test]
    fn spans_empty_columns_and_pipes() {
        // Объединённые ячейки: заголовок на два столбца и ячейка на две строки.
        let spans = "<table><caption>Сравнение</caption>\
            <tr><th rowspan=2>Узел</th><th colspan=2>Наработка</th></tr>\
            <tr><td>план</td><td>факт</td></tr>\
            <tr><td>ГТД</td><td>100</td><td>90</td></tr></table>";
        assert_eq!(text(spans), "Сравнение\n| Узел | Наработка | |\n| --- | --- | --- |\n| | план | факт |\n| ГТД | 100 | 90 |");
        // Ячейка на две строки в последнем столбце: строка ниже короче, но столбцы не съезжают.
        let tail = "<table><tr><td>а</td><td rowspan=2>б</td></tr><tr><td>в</td></tr><tr><td>г</td><td>д</td></tr></table>";
        assert_eq!(text(tail), "| а | б |\n| --- | --- |\n| в | |\n| г | д |");
        // Пустые столбец и строка-отступ уходят; знак «|» в ячейке экранируется; строки без <tr> — тоже строки.
        let gaps = "<table><tr><td>a|b</td><td>&nbsp;</td><td>1</td></tr><tr><td></td><td></td><td></td></tr><tr><td>c</td><td>\u{200b}</td><td>2 &lt; 3</td></tr></table>";
        assert_eq!(text(gaps), "| a\\|b | 1 |\n| --- | --- |\n| c | 2 < 3 |");
        // Картинка с меткой в ячейке остаётся в своей ячейке.
        let marked = "<table><tr><td>Фото</td><td>[image: a.png, attachment_id=7]</td></tr><tr><td>Номер</td><td>12</td></tr></table>";
        assert_eq!(text(marked), "| Фото | [image: a.png, attachment_id=7] |\n| --- | --- |\n| Номер | 12 |");
    }
}
