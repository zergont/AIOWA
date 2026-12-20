"""Пробный каталог людей для «секретаря» из кэша справочника AIOWA.

Запуск: python -I -X utf8 make_trial_catalog.py <копия mail.db> <папка каталога>

Берёт из таблицы directory_people записи с фото и пишет в папку каталога:
  catalog.json  — список: ФИО, должность, отдел, почта (ключ), файл фото и его размер;
  photos/NNN.jpg — фото как их отдал сервер, без пересжатия;
  catalog.html  — страница для просмотра глазами (фото вшиты, файл самодостаточный).

Базу открывает только на чтение. В консоль печатает одни счётчики: имён, адресов и
должностей в выводе нет. Каталог — личные данные: папка data/ в git не попадает.
"""
import base64
import datetime
import html
import json
import os
import sqlite3
import struct
import sys
from collections import Counter


def jpeg_size(b):
    """Размер JPEG в пикселях по заголовку SOF; None — не разобран."""
    if not b or b[:2] != b"\xff\xd8":
        return None
    i = 2
    while i + 9 < len(b):
        if b[i] != 0xFF:
            i += 1
            continue
        marker = b[i + 1]
        if marker in (0xC0, 0xC1, 0xC2):
            h, w = struct.unpack(">HH", b[i + 5:i + 9])
            return (w, h)
        if marker in (0xD8, 0x01) or 0xD0 <= marker <= 0xD7:
            i += 2
            continue
        i += 2 + struct.unpack(">H", b[i + 2:i + 4])[0]
    return None


def sort_key(name):
    return (name or "").lower().replace("ё", "е")


PAGE = """<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Каталог людей — пробный</title>
<style>
  :root { color-scheme: light; }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 28px 32px 48px; background: #f4f5f7; color: #1c2430;
         font: 15px/1.4 "Segoe UI", system-ui, sans-serif; }
  h1 { margin: 0 0 6px; font-size: 24px; font-weight: 600; }
  .lead { margin: 0 0 4px; color: #4a5565; }
  .facts { margin: 14px 0 18px; padding: 0; list-style: none; display: flex; flex-wrap: wrap; gap: 8px; }
  .facts li { background: #fff; border: 1px solid #dde1e7; border-radius: 8px; padding: 6px 12px; }
  .facts b { font-weight: 600; }
  .bar { display: flex; gap: 12px; align-items: center; flex-wrap: wrap; margin-bottom: 18px; }
  input[type=search] { flex: 1 1 260px; max-width: 420px; padding: 8px 12px; font: inherit;
         border: 1px solid #c5cbd5; border-radius: 8px; background: #fff; }
  input[type=search]:focus { outline: 2px solid #2f6fde; outline-offset: 1px; }
  label.zoom { display: flex; gap: 6px; align-items: center; color: #4a5565; }
  #shown { color: #4a5565; }
  .grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(250px, 1fr)); gap: 12px; }
  .card { display: flex; gap: 12px; align-items: flex-start; background: #fff; border: 1px solid #dde1e7;
          border-radius: 10px; padding: 12px; }
  .card img { flex: none; width: var(--side, 96px); height: var(--side, 96px); object-fit: cover;
          border-radius: 6px; background: #e8ebf0; }
  body.native .card img { width: auto; height: auto; }
  .who { min-width: 0; }
  .name { font-weight: 600; overflow-wrap: anywhere; }
  .title { margin-top: 2px; color: #2c3644; overflow-wrap: anywhere; }
  .dept { margin-top: 2px; color: #5c6779; font-size: 13px; overflow-wrap: anywhere; }
  .px { margin-top: 6px; display: inline-block; font-size: 12px; color: #5c6779; background: #eef0f4;
        border-radius: 5px; padding: 1px 6px; }
  .px.small { background: #fdecd2; color: #7a4a00; }
  .none { display: none; }
  footer { margin-top: 26px; color: #5c6779; font-size: 13px; }
</style>
</head>
<body>
<h1>Каталог людей — пробный</h1>
<p class="lead">__LEAD__</p>
<ul class="facts">__FACTS__</ul>
<div class="bar">
  <input type="search" id="q" placeholder="Найти по фамилии или должности" aria-label="Поиск по каталогу">
  <label class="zoom"><input type="checkbox" id="native"> фото в настоящем размере</label>
  <span id="shown"></span>
</div>
<div class="grid" id="grid">
__CARDS__
</div>
<footer>__FOOT__</footer>
<script>
  const q = document.getElementById('q'), cards = [...document.querySelectorAll('.card')], shown = document.getElementById('shown');
  const norm = s => s.toLowerCase().replaceAll('ё', 'е');
  function filter() {
    const needle = norm(q.value.trim());
    let n = 0;
    for (const c of cards) {
      const hit = !needle || norm(c.dataset.text).includes(needle);
      c.classList.toggle('none', !hit);
      if (hit) n++;
    }
    shown.textContent = needle ? 'показано ' + n + ' из ' + cards.length : '';
  }
  q.addEventListener('input', filter);
  document.getElementById('native').addEventListener('change', e => document.body.classList.toggle('native', e.target.checked));
</script>
</body>
</html>
"""


def main(db_path, out_dir):
    uri = "file:" + db_path.replace("\\", "/") + "?mode=ro"
    con = sqlite3.connect(uri, uri=True)
    accounts = con.execute("SELECT account_id, COUNT(*) FROM directory_people GROUP BY account_id ORDER BY 2 DESC").fetchall()
    if not accounts:
        print("в кэше справочника пусто")
        return 1
    account = accounts[0][0]
    total, asked = con.execute(
        "SELECT COUNT(*), SUM(photo_at IS NOT NULL) FROM directory_people WHERE account_id = ?", (account,)
    ).fetchone()
    rows = con.execute(
        "SELECT email, display_name, json, photo FROM directory_people WHERE account_id = ? AND photo IS NOT NULL", (account,)
    ).fetchall()
    rows.sort(key=lambda r: (sort_key(r[1]), r[0]))

    photos_dir = os.path.join(out_dir, "photos")
    os.makedirs(photos_dir, exist_ok=True)
    for old in os.listdir(photos_dir):
        if old.endswith(".jpg"):
            os.remove(os.path.join(photos_dir, old))

    people, cards, sizes = [], [], Counter()
    with_title = with_dept = 0
    for n, (email, name, extra, photo) in enumerate(rows, start=1):
        try:
            extra = json.loads(extra) if extra else {}
        except ValueError:
            extra = {}
        title = (extra.get("title") or "").strip() or None
        dept = (extra.get("department") or "").strip() or None
        size = jpeg_size(photo)
        sizes[size] += 1
        with_title += title is not None
        with_dept += dept is not None
        file_name = f"photos/{n:03d}.jpg"
        with open(os.path.join(out_dir, file_name), "wb") as f:
            f.write(photo)
        people.append({
            "id": n,
            "name": name,
            "title": title,
            "department": dept,
            "email": email,
            "photo": file_name,
            "photo_width": size[0] if size else None,
            "photo_height": size[1] if size else None,
            "photo_bytes": len(photo),
        })
        px = f"{size[0]}×{size[1]}" if size else "размер не определён"
        small = " small" if size and max(size) < 96 else ""
        text = " ".join(x for x in (name, title, dept) if x)
        cards.append(
            f'<div class="card" data-text="{html.escape(text, quote=True)}">'
            f'<img alt="" src="data:image/jpeg;base64,{base64.b64encode(photo).decode("ascii")}">'
            f'<div class="who"><div class="name">{html.escape(name or "без имени")}</div>'
            + (f'<div class="title">{html.escape(title)}</div>' if title else "")
            + (f'<div class="dept">{html.escape(dept)}</div>' if dept else "")
            + f'<span class="px{small}">фото {px}</span></div></div>'
        )

    db_time = datetime.datetime.fromtimestamp(os.path.getmtime(db_path)).strftime("%d.%m.%Y")
    made = datetime.datetime.now().strftime("%d.%m.%Y %H:%M")
    catalog = {
        "version": 1,
        "made_at": made,
        "source": f"кэш справочника AIOWA, копия базы от {db_time}",
        "people": people,
    }
    with open(os.path.join(out_dir, "catalog.json"), "w", encoding="utf-8", newline="\n") as f:
        json.dump(catalog, f, ensure_ascii=False, indent=2)
        f.write("\n")

    size_words = ", ".join(f"{w}×{h} — {k}" if (w, h) != (None, None) else f"не определён — {k}"
                           for (w, h), k in sorted(((s or (None, None)), k) for s, k in sizes.items()))
    facts = [
        f"<li><b>{len(people)}</b> с фото</li>",
        f"<li>должность у <b>{with_title}</b></li>",
        f"<li>отдел у <b>{with_dept}</b></li>",
        f"<li>размер фото: {html.escape(size_words)}</li>",
    ]
    lead = (f"Собран из того, что AIOWA уже держит в своей базе (копия от {db_time}); на сервер за ним никто не ходил. "
            "Фото показаны увеличенными, флажок справа возвращает настоящий размер.")
    foot = (f"Всего в кэше справочника {total} человек; фото запрашивали у {asked or 0}, есть у {len(people)}. "
            f"Каталог собран {made}. Рядом лежат catalog.json и папка photos — их будет читать «секретарь».")
    page = (PAGE.replace("__LEAD__", html.escape(lead)).replace("__FACTS__", "".join(facts))
            .replace("__CARDS__", "\n".join(cards)).replace("__FOOT__", html.escape(foot)))
    with open(os.path.join(out_dir, "catalog.html"), "w", encoding="utf-8", newline="\n") as f:
        f.write(page)

    print("учётных записей в кэше:", len(accounts))
    print("в кэше справочника:", total, "| фото запрашивали у:", asked or 0)
    print("в каталоге:", len(people), "| с должностью:", with_title, "| с отделом:", with_dept)
    print("размеры фото:", {f"{s[0]}x{s[1]}" if s else "?": k for s, k in sizes.items()})
    print("catalog.html, байт:", os.path.getsize(os.path.join(out_dir, "catalog.html")))
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    sys.exit(main(sys.argv[1], sys.argv[2]))
