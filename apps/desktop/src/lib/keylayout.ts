/**
 * Раскладки клавиатуры: тот же набор клавиш, прочитанный в другой раскладке (ЙЦУКЕН ↔ QWERTY).
 * Нужен подсказке упоминаний (п. 52 обкатки): «@» набирается в латинской раскладке, вернуть русскую
 * забывают — и имя «иван» выходит как «bdfy».
 */

// Клавиши по рядам: одна и та же позиция в обеих строках — одна клавиша.
const EN_KEYS = "`qwertyuiop[]asdfghjkl;'zxcvbnm,.";
const RU_KEYS = "ёйцукенгшщзхъфывапролджэячсмитьбю";
/** Клавиши-знаки латинской раскладки с Shift: в русской это заглавные буквы. */
const EN_SHIFT = '~{}:"<>';
const RU_SHIFT = "ЁХЪЖЭБЮ";

const EN_TO_RU = new Map<string, string>();
const RU_TO_EN = new Map<string, string>();
for (let i = 0; i < EN_KEYS.length; i++) {
  const en = EN_KEYS[i];
  const ru = RU_KEYS[i];
  EN_TO_RU.set(en, ru);
  RU_TO_EN.set(ru, en);
  RU_TO_EN.set(ru.toUpperCase(), en.toUpperCase());
  // У знака заглавной нет: её место занято в EN_SHIFT.
  if (en !== en.toUpperCase()) EN_TO_RU.set(en.toUpperCase(), ru.toUpperCase());
}
for (let i = 0; i < EN_SHIFT.length; i++) EN_TO_RU.set(EN_SHIFT[i], RU_SHIFT[i]);

const LATIN = /[a-z]/i;
const CYRILLIC = /[а-яё]/i;

/**
 * Набранное, как оно вышло бы в другой раскладке: латиница — русскими буквами («bdfy» → «иван»,
 * «;erjd» → «жуков»), кириллица — латинскими («шмфт» → «ivan»). Цифры, пробел и прочие знаки
 * остаются как есть. `null` — раскладку не определить: букв нет вовсе или есть и те и другие.
 */
export function otherLayout(text: string): string | null {
  const latin = LATIN.test(text);
  if (latin === CYRILLIC.test(text)) return null;
  const map = latin ? EN_TO_RU : RU_TO_EN;
  let out = "";
  for (const ch of text) out += map.get(ch) ?? ch;
  return out === text ? null : out;
}
