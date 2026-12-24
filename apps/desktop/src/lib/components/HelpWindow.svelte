<script lang="ts">
  /**
   * Окно «Справка» (F1, кнопка в шапке главного окна): разделы слева, текст справа. Текст —
   * `docs/help.md` (`lib/help.ts`), собран в страницу: окно не ходит ни в базу, ни на сервер и
   * открывается без связи. Клавиши браузера в окне выключены, поэтому поиск по справке — свой:
   * строка «Найти в справке» оставляет разделы, где есть все слова запроса, а в тексте раздела
   * найденное подсвечено (CSS Custom Highlight — разметку раздела подсветка не трогает).
   */
  import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
  import { HELP_SECTIONS, findSections, normalize, queryStems } from "../help";
  import { preventBrowserKeys } from "../hotkeys";
  import Markdown from "./Markdown.svelte";
  import WindowTitleBar from "./WindowTitleBar.svelte";

  const uid = $props.id();
  let query = $state("");
  let current = $state(HELP_SECTIONS[0]?.id ?? "");
  let content = $state<HTMLElement | null>(null);
  let searchInput = $state<HTMLInputElement | null>(null);

  const shown = $derived(findSections(query));
  /** Раздел на экране: выбранный, а если поиск его отсеял — первый из найденных. */
  const section = $derived(shown.find((s) => s.id === current) ?? shown[0] ?? null);
  const searching = $derived(query.trim() !== "");
  const stems = $derived(queryStems(query));

  /** Имя подсветки в реестре `CSS.highlights` и в стиле `::highlight(…)`. */
  const MARK = "help-find";

  // Подсветить слова запроса в открытом разделе и показать первое из них.
  $effect(() => {
    const root = content;
    const words = stems;
    void section?.id;
    CSS.highlights?.delete(MARK);
    if (!root || !words.length || !CSS.highlights) return;
    const ranges: Range[] = [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const text = normalize(node.nodeValue ?? "");
      for (const word of words) {
        for (let i = text.indexOf(word); i !== -1; i = text.indexOf(word, i + word.length)) {
          // Запрос ищется без окончания, а подсвечивается слово до конца: «смет» → «смета».
          let end = i + word.length;
          while (end < text.length && /[\p{L}\p{N}]/u.test(text[end])) end++;
          const range = document.createRange();
          range.setStart(node, i);
          range.setEnd(node, end);
          ranges.push(range);
        }
      }
    }
    if (!ranges.length) return;
    CSS.highlights.set(MARK, new Highlight(...ranges));
    // Первое вхождение — в верхнюю треть: под ним видно, о чём абзац.
    const top = ranges[0].getBoundingClientRect().top - root.getBoundingClientRect().top;
    if (top < 0 || top > root.clientHeight / 2) root.scrollTop += top - root.clientHeight / 4;
    return () => CSS.highlights?.delete(MARK);
  });

  function pick(id: string) {
    current = id;
    content?.scrollTo({ top: 0 });
  }

  /** ↑ и ↓ в строке поиска листают разделы, не уводя курсор из строки. */
  function step(by: number) {
    if (!shown.length) return;
    const i = shown.findIndex((s) => s.id === section?.id);
    pick(shown[Math.max(0, Math.min(shown.length - 1, i + by))].id);
  }

  function onSearchKey(e: KeyboardEvent) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      step(e.key === "ArrowDown" ? 1 : -1);
    }
  }

  /** Esc: сначала очищает поиск, потом закрывает окно. Ctrl+K и Ctrl+F — в строку поиска. */
  function onKey(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      if (query) {
        query = "";
        searchInput?.focus();
      } else {
        void getCurrentWebviewWindow().close().catch(() => {});
      }
    } else if ((e.ctrlKey || e.metaKey) && !e.altKey && (e.code === "KeyK" || e.code === "KeyF")) {
      e.preventDefault();
      searchInput?.focus();
      searchInput?.select();
    }
  }
</script>

<svelte:window onkeydowncapture={preventBrowserKeys} onkeydown={onKey} />

<div class="window">
  <WindowTitleBar title="Справка" />
  <div class="body">
    <nav class="nav" aria-label="Разделы справки">
      <label class="visually-hidden" for="{uid}-search">Найти в справке</label>
      <!-- svelte-ignore a11y_autofocus -->
      <input id="{uid}-search" class="search" type="search" bind:this={searchInput} bind:value={query} onkeydown={onSearchKey} placeholder="Найти в справке" autocomplete="off" autofocus />
      {#if searching}
        <p class="found caption" role="status">{shown.length ? `Разделов с этими словами: ${shown.length}` : "Ничего не найдено"}</p>
      {/if}
      <ul class="sections">
        {#each shown as s (s.id)}
          <li>
            <button class="item" class:on={s.id === section?.id} aria-current={s.id === section?.id ? "page" : undefined} onclick={() => pick(s.id)}>{s.title}</button>
          </li>
        {/each}
      </ul>
    </nav>
    <main class="content" bind:this={content}>
      {#if section}
        <article class="page">
          <h1>{section.title}</h1>
          {#key section.id}
            <Markdown source={section.body} />
          {/key}
        </article>
      {:else}
        <p class="empty caption">В справке нет таких слов. Попробуйте одно слово или его начало.</p>
      {/if}
    </main>
  </div>
</div>

<style>
  .window {
    height: 100%;
    display: flex;
    flex-direction: column;
    background: var(--bg-base);
    color: var(--fg-1);
  }
  .body {
    flex: 1;
    min-height: 0;
    display: flex;
  }
  .nav {
    flex: none;
    width: 260px;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-3);
    border-right: 1px solid var(--stroke-1);
  }
  .search {
    flex: none;
    height: var(--control-height);
    padding: 0 var(--space-2);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer);
    color: var(--fg-1);
    font: var(--text-body);
  }
  .search:focus-visible {
    outline: 2px solid var(--stroke-focus);
    outline-offset: -1px;
  }
  .found {
    margin: 0;
    color: var(--fg-2);
  }
  /* Прокручивается список разделов, строка поиска остаётся на месте. */
  .sections {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .item {
    width: 100%;
    padding: 5px var(--space-2);
    border: 0;
    border-radius: var(--radius-control);
    background: transparent;
    color: var(--fg-1);
    font: var(--text-body);
    text-align: left;
    transition: background var(--dur-fast) var(--ease-in);
  }
  .item:hover {
    background: var(--bg-hover);
  }
  .item.on {
    background: var(--bg-selected);
    font: var(--text-body-strong);
  }
  .content {
    flex: 1;
    min-width: 0;
    overflow-y: auto;
    background: var(--bg-layer);
  }
  .page {
    max-width: 760px;
    padding: var(--space-5) var(--space-6) var(--space-6);
  }
  h1 {
    margin: 0 0 var(--space-4);
    font: var(--text-subtitle);
  }
  /* Подзаголовки раздела: в окне агента они почти не отличаются от текста, справке нужны заметнее. */
  .page :global(.md .h) {
    margin: var(--space-5) 0 var(--space-2);
    font: 600 15px/22px var(--font-display);
  }
  .page :global(.md > .h:first-child) {
    margin-top: 0;
  }
  .page :global(.md p),
  .page :global(.md ul),
  .page :global(.md ol),
  .page :global(.md .table-wrap) {
    margin-bottom: var(--space-3);
  }
  .page :global(.md li) {
    margin: 4px 0;
  }
  /* Сочетание клавиш и оператор поиска читаются целиком: «Ctrl+Shift+1» посреди слова не рвётся. */
  .page :global(.md td code) {
    white-space: nowrap;
  }
  :global(::highlight(help-find)) {
    background-color: var(--accent);
    color: var(--fg-on-accent);
  }
  .empty {
    margin: 0;
    padding: var(--space-5) var(--space-6);
    color: var(--fg-2);
  }
  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
</style>
