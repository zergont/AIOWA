<script lang="ts">
  import { untrack } from "svelte";
  import { api, type ComposeRecipient, type DirectoryPerson, type RecipientSuggestion } from "../api";
  import { directoryLine, emailKey, personMatches, rememberKinds } from "../contact";
  import { escapeHtml, normalizeLink, sanitizeHtml } from "../html";
  import { hint } from "../hotkeys";
  import { otherLayout } from "../keylayout";
  import { primePhotos } from "../photos.svelte";
  import { placePopup, type Rect } from "../popover";
  import Avatar from "./Avatar.svelte";

  interface Props {
    /** HTML редактора; двусторонняя привязка. */
    value: string;
    disabled?: boolean;
    /** Минимальная высота области текста, px. */
    minHeight?: number;
    label?: string;
    /**
     * Из буфера вставляют картинки (снимок экрана, «Копировать картинку»): что с ними делать, решает
     * владелец редактора; `insert` ставит разметку туда, где была каретка в момент вставки. Без
     * обработчика картинки из буфера не вставляются.
     */
    onimages?: (files: File[], insert: (html: string) => void) => void;
    /**
     * Упоминания (п. 51 обкатки): «@» и начало имени в тексте открывают подсказку людей; выбранный
     * встаёт в текст ссылкой «@Имя», а владелец редактора добавляет его в получатели. Без обработчика
     * «@» — обычный знак (подпись, описание события).
     */
    onmention?: (person: ComposeRecipient) => void;
  }
  let { value = $bindable(""), disabled = false, minHeight = 240, label = "Текст письма", onimages, onmention }: Props = $props();

  const uid = $props.id();
  let el = $state<HTMLDivElement | null>(null);

  // Внешнее значение попадает в DOM только когда отличается: после собственного ввода они равны,
  // и каретка не сбивается.
  $effect(() => {
    if (el && el.innerHTML !== value) el.innerHTML = value;
  });

  function onInput() {
    if (el) value = el.innerHTML;
  }

  /** Поставить фокус; каретка — в начало текста (ответ пишется над подписью и цитатой). */
  export function focus() {
    const node = el;
    if (!node) return;
    node.focus();
    const sel = window.getSelection();
    if (!sel) return;
    const range = document.createRange();
    // Внутрь первого блока, а не перед ним: иначе набранное легло бы голым текстом вне абзаца.
    range.setStart(node.firstElementChild ?? node, 0);
    range.collapse(true);
    sel.removeAllRanges();
    sel.addRange(range);
  }

  // --- состояние кнопок панели -------------------------------------------------

  let fmt = $state({ bold: false, italic: false, underline: false, ul: false, ol: false });

  function refresh() {
    if (!el || document.activeElement !== el) return;
    fmt = {
      bold: document.queryCommandState("bold"),
      italic: document.queryCommandState("italic"),
      underline: document.queryCommandState("underline"),
      ul: document.queryCommandState("insertUnorderedList"),
      ol: document.queryCommandState("insertOrderedList"),
    };
  }
  function onSelection() {
    refresh();
    if (el && document.activeElement === el) updateMention();
  }
  $effect(() => {
    document.addEventListener("selectionchange", onSelection);
    return () => document.removeEventListener("selectionchange", onSelection);
  });

  function exec(cmd: string, arg?: string) {
    if (disabled || !el) return;
    el.focus();
    document.execCommand(cmd, false, arg);
    onInput();
    refresh();
  }

  /** Кнопки панели не забирают фокус у редактора: иначе пропадёт выделение, к которому применяется команда. */
  function keepFocus(e: MouseEvent) {
    e.preventDefault();
  }

  function onKey(e: KeyboardEvent) {
    if (mentionKey(e)) return;
    if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey) return;
    const code = e.code;
    if (code === "KeyB") exec("bold");
    else if (code === "KeyI") exec("italic");
    else if (code === "KeyU") exec("underline");
    else if (code === "KeyK") openLink();
    else return;
    e.preventDefault();
    // Ctrl+K в редакторе — ссылка, а не поиск по почте.
    e.stopPropagation();
  }

  // --- вставка: текст, очищенный HTML или картинка -----------------------------------

  /** Разметка — туда, где каретка была в момент вставки (пока картинка готовилась, фокус мог уйти). */
  function insertAt(range: Range | null, html: string) {
    if (disabled || !el) return;
    el.focus();
    if (range) {
      const sel = window.getSelection();
      sel?.removeAllRanges();
      sel?.addRange(range);
    }
    document.execCommand("insertHTML", false, html);
    onInput();
    refresh();
  }

  function onPaste(e: ClipboardEvent) {
    if (disabled) return;
    const data = e.clipboardData;
    if (!data) return;
    e.preventDefault();
    // Картинка в буфере без текста — снимок экрана или «Копировать картинку». Если текст есть
    // (ячейки Excel и абзац Word кладут рядом свой снимок), вставляется текст, как раньше.
    const images = Array.from(data.files ?? []).filter((f) => f.type.startsWith("image/"));
    if (images.length && onimages && !data.getData("text/plain").trim()) {
      const sel = window.getSelection();
      const range = sel && sel.rangeCount > 0 && el?.contains(sel.anchorNode) ? sel.getRangeAt(0).cloneRange() : null;
      onimages(images, (html) => insertAt(range, html));
      return;
    }
    const html = data.getData("text/html");
    if (html) {
      const clean = sanitizeHtml(html);
      if (clean.trim()) {
        exec("insertHTML", clean);
        return;
      }
    }
    const text = data.getData("text/plain");
    if (text) exec("insertText", text);
  }

  // --- ссылка -------------------------------------------------------------------

  let linkOpen = $state(false);
  let linkUrl = $state("");
  let linkError = $state<string | null>(null);
  let linkInput = $state<HTMLInputElement | null>(null);
  let savedRange: Range | null = null;

  function openLink() {
    if (disabled) return;
    const sel = window.getSelection();
    savedRange = sel && sel.rangeCount > 0 && el?.contains(sel.anchorNode) ? sel.getRangeAt(0).cloneRange() : null;
    linkUrl = "";
    linkError = null;
    linkOpen = true;
  }
  $effect(() => {
    if (linkOpen) untrack(() => linkInput?.focus());
  });

  function applyLink() {
    const url = normalizeLink(linkUrl);
    if (!url) {
      linkError = "Нужен адрес вида https://… или mailto:…";
      return;
    }
    linkOpen = false;
    if (!el) return;
    el.focus();
    const sel = window.getSelection();
    if (sel && savedRange) {
      sel.removeAllRanges();
      sel.addRange(savedRange);
    }
    if (!savedRange || savedRange.collapsed) exec("insertHTML", `<a href="${escapeHtml(url)}">${escapeHtml(url)}</a>`);
    else exec("createLink", url);
    savedRange = null;
  }

  function closeLink() {
    linkOpen = false;
    savedRange = null;
    el?.focus();
  }

  function onLinkKey(e: KeyboardEvent) {
    if (e.key === "Enter") {
      e.preventDefault();
      e.stopPropagation();
      applyLink();
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeLink();
    }
  }

  // --- упоминания: «@имя» (п. 51 обкатки) -----------------------------------------
  // Как в OWA: «@» и начало имени открывают у каретки подсказку людей — сначала адреса из переписки,
  // следом справочник организации. Выбранный встаёт в текст ссылкой «@Имя» на его адрес, а владелец
  // редактора (`onmention`) добавляет его в получатели. Подсказка появляется с первой буквы после «@»
  // и только когда есть кого показать: «@» в адресе почты или перед временем («в @ 15:00») — текст.
  // Другая раскладка (п. 52 обкатки): «@» ставят в латинской раскладке, вернуть русскую забывают, и
  // «иван» выходит как «bdfy». Если по набранному никого нет, список показывает тех, кто находится по
  // тем же клавишам в другой раскладке.

  /** «@» с набранным именем у каретки: узел текста, место «@» и каретки в нём, имя и где это на экране. */
  interface MentionCtx {
    node: Text;
    start: number;
    end: number;
    query: string;
    /** Набранное годится как имя само; false — в нём знаки, и смысл есть только у `alt` («;erjd»). */
    plain: boolean;
    /** Те же клавиши в другой раскладке, если из них выходит имя. */
    alt: string | null;
    rect: Rect;
  }
  interface MentionOption {
    key: string;
    name: string | null;
    email: string;
    /** Должность · отдел из справочника (если известны). */
    line: string;
  }

  const MENTION_LIMIT = 6;
  const MENTION_LOCAL_DELAY_MS = 120;
  const MENTION_DIR_DELAY_MS = 300;
  /** Справочник спрашивается с этой длины набранного (короче бэкенд отдаёт пусто). */
  const MENTION_DIR_MIN = 2;
  /** Имя после «@»: слово и, возможно, второе («Иван Пет»); третье слово — уже обычный текст. */
  const MENTION_QUERY = /^[\p{L}\p{N}._-]{1,30}(?: [\p{L}\p{N}._-]{0,30})?$/u;
  /** Знак перед «@», при котором это не упоминание: буква или цифра — значит, адрес почты. */
  const MENTION_GLUED = /[\p{L}\p{N}._@-]/u;

  // Узел DOM внутри: без прокси.
  let mention = $state.raw<MentionCtx | null>(null);
  let mLocal = $state<RecipientSuggestion[]>([]);
  let mLocalFor = $state<string | null>(null);
  let mDir = $state<DirectoryPerson[]>([]);
  let mDirFor = $state<string | null>(null);
  /** Найденное по тем же клавишам в другой раскладке: в списке, когда по набранному никого нет. */
  let mAltLocal = $state<RecipientSuggestion[]>([]);
  let mAltLocalFor = $state<string | null>(null);
  let mAltDir = $state<DirectoryPerson[]>([]);
  let mAltDirFor = $state<string | null>(null);
  let mDirBusy = $state(false);
  /** Подсвеченный вариант — по ключу: ответ справочника перестраивает список. */
  let mActive = $state<string | null>(null);
  let mPop = $state<HTMLDivElement | null>(null);
  let mPos = $state({ left: 0, top: 0 });
  /** «@», у которого подсказку закрыли клавишей Esc: пока каретка у него, она не открывается снова. */
  let mDismissed: { node: Text; start: number } | null = null;
  /** Номер последнего запроса подсказок: ответ устаревшего не показываем. */
  let mRequest = 0;
  let mLocalTimer: ReturnType<typeof setTimeout> | undefined;
  let mDirTimer: ReturnType<typeof setTimeout> | undefined;

  /**
   * Список по имени `q`: переписка первой, следом справочник, без повторов. Ответ по этому самому
   * имени — целиком; по прежнему — только то, что подходит к новому.
   */
  function mentionOptions(q: string, mail: RecipientSuggestion[], mailFor: string | null, people: DirectoryPerson[], peopleFor: string | null): MentionOption[] {
    const local = mailFor === q ? mail : mail.filter((s) => personMatches(s, q));
    const dir = peopleFor === q ? people : people.filter((p) => personMatches(p, q));
    const byEmail = new Map(dir.map((p) => [emailKey(p.email), p] as const));
    const seen = new Set<string>();
    const out: MentionOption[] = [];
    for (const s of local) {
      const k = emailKey(s.email);
      if (!k || seen.has(k)) continue;
      seen.add(k);
      const d = byEmail.get(k);
      out.push({ key: k, name: s.name?.trim() || d?.name?.trim() || null, email: s.email.trim(), line: directoryLine(d) });
    }
    for (const p of dir) {
      const k = emailKey(p.email);
      if (!k || seen.has(k)) continue;
      seen.add(k);
      out.push({ key: k, name: p.name?.trim() || null, email: (p.email ?? "").trim(), line: directoryLine(p) });
    }
    return out.slice(0, MENTION_LIMIT);
  }
  /** По набранному как есть; никого — по тем же клавишам в другой раскладке. */
  const mOptions = $derived.by<MentionOption[]>(() => {
    const m = mention;
    if (!m) return [];
    const direct = m.plain ? mentionOptions(m.query, mLocal, mLocalFor, mDir, mDirFor) : [];
    if (direct.length || m.alt === null) return direct;
    return mentionOptions(m.alt, mAltLocal, mAltLocalFor, mAltDir, mAltDirFor);
  });
  const mCur = $derived.by(() => {
    if (!mOptions.length) return -1;
    const i = mActive === null ? -1 : mOptions.findIndex((o) => o.key === mActive);
    return i >= 0 ? i : 0;
  });
  const mOpen = $derived(mention !== null && !disabled && (mOptions.length > 0 || mDirBusy));
  const mentionOn = $derived(mention !== null);

  /** «@имя» прямо перед кареткой, если каретка стоит в тексте редактора и не внутри ссылки. */
  function mentionAtCaret(): MentionCtx | null {
    if (!el || !onmention || disabled) return null;
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || !sel.isCollapsed) return null;
    const node = sel.anchorNode;
    if (!(node instanceof Text) || !el.contains(node)) return null;
    // В ссылке (и в готовом упоминании) «@» — часть её текста.
    const link = node.parentElement?.closest("a");
    if (link && el.contains(link)) return null;
    const end = sel.anchorOffset;
    const before = node.data.slice(0, end);
    const start = before.lastIndexOf("@");
    if (start < 0 || (start > 0 && MENTION_GLUED.test(before[start - 1]))) return null;
    // Пробел в конце набранного редактор держит неразрывным, пока за ним нет буквы.
    const query = before.slice(start + 1).replace(/ /g, " ");
    const plain = MENTION_QUERY.test(query);
    // Имя должно выйти хотя бы в одной раскладке: «;erjd» само не имя, но по клавишам это «жуков».
    let alt = otherLayout(query);
    if (alt !== null && !MENTION_QUERY.test(alt)) alt = null;
    if (!plain && alt === null) return null;
    const range = document.createRange();
    range.setStart(node, start);
    range.setEnd(node, end);
    const r = range.getClientRects()[0] ?? range.getBoundingClientRect();
    return { node, start, end, query, plain, alt, rect: { left: r.left, top: r.top, right: r.right, bottom: r.bottom } };
  }

  function closeMention() {
    mRequest++;
    clearTimeout(mLocalTimer);
    clearTimeout(mDirTimer);
    mention = null;
    mLocal = [];
    mLocalFor = null;
    mDir = [];
    mDirFor = null;
    mAltLocal = [];
    mAltLocalFor = null;
    mAltDir = [];
    mAltDirFor = null;
    mDirBusy = false;
    mActive = null;
  }

  /** Сверить подсказку с тем, что стоит у каретки: зовётся после ввода, сдвига каретки и прокрутки. */
  function updateMention() {
    const ctx = mentionAtCaret();
    if (!ctx) {
      mDismissed = null;
      if (mention) closeMention();
      return;
    }
    if (mDismissed && mDismissed.node === ctx.node && mDismissed.start === ctx.start) return;
    mDismissed = null;
    const changed = mention?.query !== ctx.query;
    mention = ctx;
    if (changed) searchMention(ctx);
  }

  function searchMention(ctx: MentionCtx) {
    const n = ++mRequest;
    const { query: q, plain, alt } = ctx;
    clearTimeout(mLocalTimer);
    clearTimeout(mDirTimer);
    mActive = null;
    mLocalTimer = setTimeout(async () => {
      // Подсказка — удобство, не действие: отказ бэкенда оставляет список без адресов из переписки.
      const ask = (text: string) => api.recipientsSuggest(text, MENTION_LIMIT).catch(() => [] as RecipientSuggestion[]);
      const got = plain ? await ask(q) : [];
      if (n !== mRequest) return;
      mLocal = got;
      mLocalFor = q;
      // По набранному в переписке никого: те же клавиши в другой раскладке.
      const other = alt !== null && !got.length ? await ask(alt) : [];
      if (n !== mRequest) return;
      mAltLocal = other;
      mAltLocalFor = alt;
      void primePhotos([...got, ...other].map((s) => s.email));
    }, MENTION_LOCAL_DELAY_MS);
    if (q.length < MENTION_DIR_MIN) {
      mDirBusy = false;
      return;
    }
    mDirBusy = true;
    mDirTimer = setTimeout(async () => {
      /** Справочник по имени `text`; возвращает, сколько человек в итоге показано. */
      const ask = async (text: string, show: (people: DirectoryPerson[]) => void): Promise<number> => {
        let shown = 0;
        const put = (people: DirectoryPerson[]) => {
          if (n !== mRequest) return;
          rememberKinds(people);
          shown = people.length;
          show(people);
          void primePhotos(people.map((p) => p.email));
        };
        // Кэш справочника — сразу (без сети), ответ сервера — следом и важнее.
        let answered = false;
        void api
          .directorySearch(text, MENTION_LIMIT, true)
          .then((res) => {
            if (!answered) put(res?.people ?? []);
          })
          .catch(() => {});
        try {
          const res = await api.directorySearch(text, MENTION_LIMIT);
          answered = true;
          put(res?.people ?? []);
        } catch {
          // Сервер не ответил: остаётся кэш справочника и адреса из переписки.
        }
        return shown;
      };
      try {
        const found = plain
          ? await ask(q, (people) => {
              mDir = people;
              mDirFor = q;
            })
          : 0;
        if (n !== mRequest) return;
        // Никого ни в справочнике, ни в переписке: справочник — по другой раскладке. Иначе сервер
        // лишний раз не спрашиваем: найденное по набранному всё равно идёт в список первым.
        const nobody = found === 0 && !(mLocalFor === q && mLocal.length > 0);
        if (alt !== null && nobody) {
          await ask(alt, (people) => {
            mAltDir = people;
            mAltDirFor = alt;
          });
        } else {
          mAltDir = [];
          mAltDirFor = alt;
        }
      } finally {
        if (n === mRequest) mDirBusy = false;
      }
    }, MENTION_DIR_DELAY_MS);
  }

  /** Поставить упоминание на место набранного «@имя» и сообщить владельцу, кого упомянули. */
  function pickMention(o: MentionOption) {
    const m = mention;
    closeMention();
    // Текст могли заменить снаружи, пока список был открыт: узла с «@» в редакторе уже нет.
    if (!m || !el || disabled || !el.contains(m.node)) return;
    el.focus();
    const sel = window.getSelection();
    if (!sel) return;
    const range = document.createRange();
    try {
      range.setStart(m.node, m.start);
      range.setEnd(m.node, Math.min(m.end, m.node.length));
    } catch {
      return;
    }
    sel.removeAllRanges();
    sel.addRange(range);
    // Пробел после ссылки — неразрывный: обычный в конце строки пропал бы, и набор продолжил бы ссылку.
    document.execCommand("insertHTML", false, `<a href="mailto:${escapeHtml(o.email)}">@${escapeHtml(o.name || o.email)}</a>&nbsp;`);
    onInput();
    refresh();
    onmention?.({ name: o.name, email: o.email });
  }

  /** Клавиши подсказки упоминаний; true — клавиша обработана здесь. */
  function mentionKey(e: KeyboardEvent): boolean {
    if (!mOpen || e.ctrlKey || e.metaKey || e.altKey) return false;
    if (e.key === "Escape") {
      if (mention) mDismissed = { node: mention.node, start: mention.start };
      closeMention();
    } else if (!mOptions.length) {
      return false;
    } else if (e.key === "ArrowDown") {
      mActive = mOptions[(mCur + 1) % mOptions.length].key;
    } else if (e.key === "ArrowUp") {
      mActive = mOptions[(mCur - 1 + mOptions.length) % mOptions.length].key;
    } else if ((e.key === "Enter" || e.key === "Tab") && !e.shiftKey) {
      pickMention(mOptions[mCur]);
    } else {
      return false;
    }
    e.preventDefault();
    // Esc не должен закрыть письмо, Enter — уйти выше.
    e.stopPropagation();
    return true;
  }

  // Положение списка — под набранным «@имя» (или над ним, если снизу не помещается).
  $effect(() => {
    const m = mention;
    const pop = mPop;
    void mOptions.length;
    void mDirBusy;
    if (!m || !pop) return;
    mPos = placePopup(m.rect, pop.offsetWidth, pop.offsetHeight);
  });
  // Письмо прокрутили или окно изменило размер: набранное уехало, список едет за ним.
  $effect(() => {
    if (!mentionOn) return;
    const again = () => updateMention();
    window.addEventListener("scroll", again, true);
    window.addEventListener("resize", again);
    return () => {
      window.removeEventListener("scroll", again, true);
      window.removeEventListener("resize", again);
    };
  });
  $effect(() => () => {
    clearTimeout(mLocalTimer);
    clearTimeout(mDirTimer);
  });
</script>

<div class="editor" class:disabled>
  <div class="toolbar" role="toolbar" aria-label="Форматирование" aria-controls="{uid}-text">
    <button class="tb" class:on={fmt.bold} onmousedown={keepFocus} onclick={() => exec("bold")} {disabled} aria-label="Жирный" title={hint("Жирный", "editor-bold")} aria-pressed={fmt.bold}><span class="glyph b">Ж</span></button>
    <button class="tb" class:on={fmt.italic} onmousedown={keepFocus} onclick={() => exec("italic")} {disabled} aria-label="Курсив" title={hint("Курсив", "editor-italic")} aria-pressed={fmt.italic}><span class="glyph i">К</span></button>
    <button class="tb" class:on={fmt.underline} onmousedown={keepFocus} onclick={() => exec("underline")} {disabled} aria-label="Подчёркнутый" title={hint("Подчёркнутый", "editor-underline")} aria-pressed={fmt.underline}><span class="glyph u">Ч</span></button>
    <span class="sep" aria-hidden="true"></span>
    <button class="tb" class:on={fmt.ul} onmousedown={keepFocus} onclick={() => exec("insertUnorderedList")} {disabled} aria-label="Маркированный список" title="Маркированный список" aria-pressed={fmt.ul}>
      <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="M6 4h8M6 8h8M6 12h8" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" /><circle cx="3" cy="4" r="1" fill="currentColor" /><circle cx="3" cy="8" r="1" fill="currentColor" /><circle cx="3" cy="12" r="1" fill="currentColor" /></svg>
    </button>
    <button class="tb" class:on={fmt.ol} onmousedown={keepFocus} onclick={() => exec("insertOrderedList")} {disabled} aria-label="Нумерованный список" title="Нумерованный список" aria-pressed={fmt.ol}>
      <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="M6.5 4h7M6.5 8h7M6.5 12h7" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" /><path d="M2.2 3.2 3.2 2.5v3M2 7.2c.3-.5 1.8-.6 1.8.2 0 .7-1.8 1.2-1.8 2.1h2M2 11c.5-.4 1.9-.4 1.9.3 0 .4-.5.6-.9.6.5 0 1 .2 1 .7 0 .7-1.4.8-2 .4" fill="none" stroke="currentColor" stroke-width="1" stroke-linecap="round" stroke-linejoin="round" /></svg>
    </button>
    <span class="sep" aria-hidden="true"></span>
    <span class="link-wrap">
      <button class="tb" onmousedown={keepFocus} onclick={openLink} {disabled} aria-label="Ссылка…" title={hint("Ссылка", "editor-link")} aria-haspopup="dialog" aria-expanded={linkOpen}>
        <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="M6.5 9.5a3 3 0 0 0 4.2 0l2-2a3 3 0 0 0-4.2-4.2l-1 1M9.5 6.5a3 3 0 0 0-4.2 0l-2 2a3 3 0 0 0 4.2 4.2l1-1" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" /></svg>
      </button>
      {#if linkOpen}
        <div class="popup link-pop" role="dialog" aria-label="Адрес ссылки">
          <input bind:this={linkInput} bind:value={linkUrl} type="text" placeholder="https://…" aria-label="Адрес ссылки" autocomplete="off" spellcheck="false" onkeydown={onLinkKey} oninput={() => (linkError = null)} />
          <button class="btn primary" onclick={applyLink}>Вставить</button>
          <button class="btn" onclick={closeLink}>Отмена</button>
          {#if linkError}<div class="link-error caption" role="alert">{linkError}</div>{/if}
        </div>
      {/if}
    </span>
    <button class="tb" onmousedown={keepFocus} onclick={() => exec("removeFormat")} {disabled} aria-label="Очистить формат" title="Очистить формат">
      <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="M3 3h8M7 3l-2.5 8M10 9.5l4 4m0-4-4 4" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" /></svg>
    </button>
  </div>
  <div
    class="text"
    id="{uid}-text"
    bind:this={el}
    contenteditable={disabled ? "false" : "true"}
    role="textbox"
    aria-multiline="true"
    aria-label={label}
    aria-disabled={disabled}
    tabindex={disabled ? -1 : 0}
    spellcheck="true"
    aria-autocomplete={onmention ? "list" : undefined}
    aria-controls={mOpen ? `${uid}-mentions` : undefined}
    aria-activedescendant={mOpen && mCur >= 0 ? `${uid}-m${mCur}` : undefined}
    style="min-height: {minHeight}px"
    oninput={() => (onInput(), updateMention())}
    onkeydown={onKey}
    onpaste={onPaste}
    onfocus={refresh}
    onblur={closeMention}
  ></div>
  {#if mOpen}
    <!-- Нажатие в списке не уводит фокус из текста: иначе пропала бы каретка, на место которой встаёт упоминание. -->
    <div class="popup mention-pop" bind:this={mPop} id="{uid}-mentions" role="listbox" aria-label="Кого упомянуть" tabindex="-1" style="left: {mPos.left}px; top: {mPos.top}px" onmousedown={(e) => e.preventDefault()}>
      {#each mOptions as o, i (o.key)}
        <div class="m-opt" class:active={i === mCur} id="{uid}-m{i}" role="option" aria-selected={i === mCur} tabindex="-1" onmousedown={(e) => (e.preventDefault(), pickMention(o))} onpointermove={() => (mActive = o.key)}>
          <Avatar name={o.name} email={o.email} size={28} />
          <div class="m-who">
            <div class="m-name">{o.name || o.email}</div>
            {#if o.name || o.line}<div class="m-sub caption">{[o.name ? o.email : "", o.line].filter(Boolean).join(" · ")}</div>{/if}
          </div>
        </div>
      {/each}
      {#if mDirBusy}<div class="m-hint caption" role="status">Ищу в справочнике…</div>{/if}
    </div>
  {/if}
</div>

<style>
  .editor {
    display: flex;
    flex-direction: column;
    border: 1px solid var(--stroke-1);
    border-bottom-color: var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    overflow: visible;
  }
  .editor:focus-within {
    border-bottom: 2px solid var(--accent);
  }
  .editor.disabled {
    opacity: 0.7;
  }
  .toolbar {
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 4px 6px;
    border-bottom: 1px solid var(--stroke-1);
  }
  .tb {
    width: 28px;
    height: 28px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-control);
    color: var(--fg-2);
    transition:
      background var(--dur-fast) var(--ease-in),
      color var(--dur-fast) var(--ease-in);
  }
  .tb:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--fg-1);
  }
  .tb:active:not(:disabled) {
    background: var(--bg-pressed);
  }
  .tb.on {
    background: var(--accent-soft);
    color: var(--accent);
  }
  .tb:disabled {
    color: var(--fg-disabled);
  }
  .tb:focus-visible {
    outline-offset: -2px;
  }
  .glyph {
    font: var(--text-body);
    line-height: 1;
  }
  .glyph.b {
    font-weight: 700;
  }
  .glyph.i {
    font-style: italic;
  }
  .glyph.u {
    text-decoration: underline;
  }
  .sep {
    width: 1px;
    height: 16px;
    margin: 0 4px;
    background: var(--stroke-2);
  }
  .link-wrap {
    position: relative;
    display: inline-flex;
  }
  .link-pop {
    position: absolute;
    left: 0;
    top: 32px;
    width: 360px;
    padding: var(--space-2);
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    align-items: center;
  }
  .link-pop input {
    flex: 1;
    min-width: 140px;
    height: 28px;
    padding: 0 8px;
    border: 1px solid var(--stroke-1);
    border-bottom-color: var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    outline: none;
    user-select: text;
  }
  .link-pop input:focus {
    border-bottom: 2px solid var(--accent);
  }
  .link-error {
    width: 100%;
    color: var(--danger);
  }
  .btn {
    height: 28px;
    padding: 0 10px;
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    white-space: nowrap;
    transition: background var(--dur-fast) var(--ease-in);
  }
  .btn:hover {
    background: var(--bg-hover);
  }
  .btn.primary {
    background: var(--accent);
    border-color: var(--accent);
    color: var(--fg-on-accent);
  }
  .btn.primary:hover {
    background: var(--accent-hover);
  }

  /* --- подсказка упоминаний: у каретки, положение задаёт сценарий --- */
  .mention-pop {
    width: 320px;
    max-width: calc(100vw - 16px);
    max-height: min(320px, 55vh);
    overflow-y: auto;
    padding: var(--space-1);
  }
  .m-opt {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-height: 40px;
    padding: 4px var(--space-2);
    border-radius: var(--radius-control);
    min-width: 0;
    cursor: default;
  }
  .m-opt.active {
    background: var(--bg-selected);
  }
  .m-who {
    min-width: 0;
  }
  .m-name,
  .m-sub {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .m-hint {
    padding: 4px var(--space-2);
  }

  /* Текст письма — светлая «бумага» в любой теме, как фрейм прочитанного письма. */
  .text {
    flex: 1;
    padding: 12px 16px;
    background: #fff;
    color: #1f1f1f;
    font: 14px/1.5 "Segoe UI Variable Text", "Segoe UI", Inter, system-ui, sans-serif;
    outline: none;
    overflow-wrap: anywhere;
    user-select: text;
    cursor: text;
    border-radius: 0 0 var(--radius-control) var(--radius-control);
  }
  .text:focus-visible {
    outline: none;
  }
  .text[contenteditable="false"] {
    cursor: default;
  }
  .text :global(a) {
    color: #005fb8;
  }
  .text :global(blockquote) {
    border-left: 3px solid #ddd;
    margin: 8px 0;
    padding: 0 12px;
    color: #555;
  }
  .text :global(img) {
    max-width: 100%;
    height: auto;
  }
  .text :global(table) {
    max-width: 100%;
  }
</style>
