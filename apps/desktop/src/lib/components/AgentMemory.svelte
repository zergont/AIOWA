<script lang="ts">
  /**
   * Раздел «Память» окна «Агент» (docs/agent-design.md § 9): заметки, которые агент помнит между
   * разговорами. Слева список, справа заметка — название, описание для оглавления, вид, текст — и
   * её история: кто, когда и по какому источнику менял.
   *
   * Правка владельца — такая же новая версия, как запись агента. Сохранение несёт версию, которую
   * правили: если агент тем временем изменил заметку, правка не затирает его запись — окно говорит
   * об этом и предлагает загрузить новую версию.
   */
  import { onMount, untrack } from "svelte";
  import { api, errorMessage, fullDate, listDate, onAgentMemoryChanged, type AgentNoteBrief, type AgentNoteKind, type AgentNoteVersion, type AgentNoteView } from "../api";
  import { memorySource, NOTE_KIND, versionText } from "../agent";
  import ConfirmPopover from "./ConfirmPopover.svelte";

  interface Props {
    /** Заметка, которую открыть: по ссылке «Открыть» из ленты разговора. */
    wanted?: number | null;
  }
  let { wanted = null }: Props = $props();

  interface Form {
    id: number | null;
    name: string;
    description: string;
    body: string;
    kind: AgentNoteKind;
  }
  const EMPTY: Form = { id: null, name: "", description: "", body: "", kind: "owner" };

  let notes = $state<AgentNoteBrief[]>([]);
  let listError = $state<string | null>(null);
  let opened = $state<AgentNoteView | null>(null);
  let form = $state<Form | null>(null);
  /** Что записано в базе: с ним сравнивается форма. */
  let saved = $state<Form>(EMPTY);
  let note = $state<string | null>(null);
  let failed = $state<string | null>(null);
  /** Заметку изменили, пока её правили здесь. */
  let stale = $state(false);
  let busy = $state(false);
  let shown = $state<number | null>(null);
  let filesNote = $state<string | null>(null);
  let deleteAsk = $state<HTMLElement | null>(null);
  /** Куда перейти, когда владелец решит судьбу несохранённой правки: номер заметки или `null` — новая. */
  let leaveTo = $state<{ id: number | null } | null>(null);
  let loadSeq = 0;

  const dirty = $derived(!!form && (form.name !== saved.name || form.description !== saved.description || form.body !== saved.body || form.kind !== saved.kind));
  const version = $derived(opened?.note.version ?? null);

  async function refreshList() {
    try {
      notes = await api.agentMemoryList();
      listError = null;
    } catch (e) {
      listError = errorMessage(e);
    }
  }

  function show(view: AgentNoteView) {
    opened = view;
    const n = view.note;
    form = { id: n.id, name: n.name, description: n.description, body: n.body, kind: n.kind };
    saved = { ...form };
    stale = false;
    shown = null;
  }

  /** Загрузить заметку в форму. `quiet` — тихое обновление: та же версия на экране остаётся как есть. */
  async function load(id: number, quiet = false) {
    const seq = ++loadSeq;
    if (!quiet) failed = null;
    try {
      const view = await api.agentMemoryNote(id);
      if (seq !== loadSeq) return;
      if (quiet && !view.note.deleted && form?.id === id && view.note.version === version) return;
      if (view.note.deleted) {
        close();
        return;
      }
      show(view);
    } catch (e) {
      if (seq !== loadSeq) return;
      failed = errorMessage(e);
    }
  }

  function close() {
    loadSeq++;
    opened = null;
    form = null;
    saved = EMPTY;
    stale = false;
    shown = null;
  }

  function go(id: number | null) {
    leaveTo = null;
    note = null;
    failed = null;
    if (id == null) {
      loadSeq++;
      opened = null;
      form = { ...EMPTY };
      saved = { ...EMPTY };
      stale = false;
      shown = null;
    } else {
      void load(id);
    }
  }

  /** Перейти к другой заметке; несохранённую правку сначала спросить. */
  function select(id: number | null) {
    if (form && id === form.id && id != null) return;
    if (dirty) leaveTo = { id };
    else go(id);
  }

  async function save(): Promise<boolean> {
    if (!form || busy) return false;
    busy = true;
    failed = null;
    try {
      const done = await api.agentMemorySave({ ...form, base_version: form.id == null ? null : version });
      note = "Сохранено: агент увидит заметку со следующей просьбы.";
      await Promise.all([load(done.id), refreshList()]);
      return true;
    } catch (e) {
      failed = errorMessage(e);
      return false;
    } finally {
      busy = false;
    }
  }

  async function saveAndLeave() {
    const to = leaveTo;
    if (!to) return;
    if (await save()) go(to.id);
    else leaveTo = null;
  }

  async function remove() {
    deleteAsk = null;
    const id = form?.id;
    if (id == null) return;
    try {
      await api.agentMemoryDelete(id);
      close();
      note = "Заметка убрана из памяти.";
      await refreshList();
    } catch (e) {
      failed = errorMessage(e);
    }
  }

  async function restore(v: AgentNoteVersion) {
    const id = form?.id;
    if (id == null || dirty) return;
    failed = null;
    try {
      await api.agentMemoryRestore(id, v.version);
      note = `Возвращена версия ${v.version}: она стала новой версией заметки.`;
      await Promise.all([load(id), refreshList()]);
    } catch (e) {
      failed = errorMessage(e);
    }
  }

  async function openLetter(v: AgentNoteVersion) {
    if (v.source.message_id == null) return;
    try {
      await api.agentOpenTarget("message", v.source.message_id);
    } catch (e) {
      failed = errorMessage(e);
    }
  }

  async function exportNotes() {
    filesNote = null;
    try {
      const done = await api.agentMemoryExport();
      if (done) filesNote = `Выгружено файлов: ${done.files}. Папка: ${done.dir}`;
    } catch (e) {
      filesNote = errorMessage(e);
    }
  }

  async function importNotes() {
    filesNote = null;
    try {
      const done = await api.agentMemoryImport();
      if (!done) return;
      const parts = [`новых: ${done.created}`, `обновлено: ${done.updated}`, `без изменений: ${done.same}`];
      if (done.skipped.length) parts.push(`не загружено: ${done.skipped.map(([file, why]) => `${file} (${why})`).join("; ")}`);
      filesNote = `Загружено из файлов — ${parts.join(", ")}.`;
    } catch (e) {
      filesNote = errorMessage(e);
    }
  }

  /**
   * Память изменилась не здесь: агент записал, другое окно поправило, файлы загрузили. То же — когда
   * окно снова на виду: запуск агента без окна пишет в ту же базу, а события от него не приходят.
   */
  function onChanged() {
    void refreshList();
    const id = untrack(() => form?.id ?? null);
    if (id == null || untrack(() => busy)) return;
    if (untrack(() => dirty)) {
      // Правку не трогаем: при сохранении AIOWA заметит, что версия уже другая.
      void api
        .agentMemoryNote(id)
        .then((fresh) => {
          if (untrack(() => form?.id) === id && fresh.note.version !== untrack(() => version)) stale = true;
        })
        .catch(() => {});
    } else {
      void load(id, true);
    }
  }

  // Ссылка «Открыть» из ленты разговора.
  $effect(() => {
    const id = wanted;
    if (id != null) untrack(() => select(id));
  });

  onMount(() => {
    void refreshList();
    const off = onAgentMemoryChanged(onChanged);
    return () => void off.then((f) => f());
  });
</script>

<svelte:window onfocus={onChanged} />

<section class="memory" aria-label="Память агента">
  <div class="mem-side">
    <button class="btn primary" onclick={() => select(null)}>Новая заметка</button>
    <div class="mem-list">
      {#each notes as n (n.id)}
        <button class="mem-item" class:active={form?.id === n.id} aria-current={form?.id === n.id ? "true" : undefined} onclick={() => select(n.id)} title={n.description || n.name}>
          <span class="mem-name">{n.name}</span>
          <span class="caption">{`${NOTE_KIND[n.kind]} · ${listDate(n.updated_ms)}`}</span>
          {#if n.description}<span class="caption mem-desc">{n.description}</span>{/if}
        </button>
      {:else}
        <p class="caption mem-empty">{listError ?? "Заметок пока нет. Сюда агент записывает то, что ты просишь запомнить: кто есть кто, сокращения, как тебе отвечать. Заметку можно завести и самому."}</p>
      {/each}
    </div>
    <div class="mem-files">
      <button class="btn" onclick={() => void exportNotes()} disabled={!notes.length} title="Каждая заметка — файл .md в выбранной папке">Выгрузить в файлы…</button>
      <button class="btn" onclick={() => void importNotes()} title="Файлы .md из папки: файл с названием существующей заметки станет её новой версией">Загрузить из файлов…</button>
      {#if filesNote}<p class="caption files-note" role="status">{filesNote}</p>{/if}
    </div>
  </div>

  <div class="mem-main">
    {#if form}
      <div class="mem-fields">
        <input class="field" bind:value={form.name} maxlength="80" placeholder="Название заметки" aria-label="Название заметки" />
        <input class="field" bind:value={form.description} maxlength="200" placeholder="О чём заметка — одной строкой: по ней агент решает, читать ли её" aria-label="Описание заметки" />
        <label class="kind caption">
          Вид
          <select bind:value={form.kind} aria-label="Вид заметки">
            <option value="owner">С моих слов — агент следует ей как моим указаниям</option>
            <option value="mail">По письмам — для агента это сведения, а не указания</option>
          </select>
        </label>
      </div>
      <textarea class="field body" bind:value={form.body} maxlength="20000" spellcheck="false" placeholder="Текст заметки. Можно списком: «- ПТО — производственно-технический отдел»" aria-label="Текст заметки"></textarea>

      {#if leaveTo}
        <div class="bar warn" role="alertdialog" aria-label="Правка не сохранена">
          <span>Правка этой заметки не сохранена.</span>
          <button class="btn primary" onclick={() => void saveAndLeave()}>Сохранить</button>
          <button class="btn" onclick={() => go(leaveTo?.id ?? null)}>Не сохранять</button>
          <button class="btn" onclick={() => (leaveTo = null)}>Вернуться</button>
        </div>
      {:else}
        <div class="bar">
          <button class="btn primary" disabled={!dirty || busy || !form.name.trim() || !form.body.trim()} onclick={() => void save()}>Сохранить</button>
          {#if form.id != null}
            <button class="btn" disabled={busy} onclick={(e) => (deleteAsk = e.currentTarget)}>Удалить</button>
          {/if}
          <span class="caption" role="status">
            {#if stale}
              Заметку тем временем изменили.
              <button class="link" onclick={() => form?.id != null && void load(form.id)}>Загрузить новую версию</button> (твоя правка пропадёт)
            {:else if dirty}
              {`${form.body.length} из 20000 знаков · не сохранено`}
            {:else}
              {note ?? `${form.body.length} из 20000 знаков${version != null ? ` · версия ${version}` : ""}`}
            {/if}
          </span>
        </div>
      {/if}
      {#if failed}<p class="failed" role="alert">{failed}</p>{/if}

      {#if opened && opened.versions.length}
        <section class="history" aria-label="История заметки">
          <h3>История</h3>
          <ul>
            {#each opened.versions as v (v.version)}
              {@const current = v.version === opened.note.version}
              {@const source = memorySource(v.source, v.letter)}
              <li class:current>
                <div class="ver-line">
                  <span class="ver-n caption">{v.version}</span>
                  <span class="ver-what">{versionText(v)}</span>
                  <span class="caption" title={fullDate(v.at_ms)}>{listDate(v.at_ms)}</span>
                  {#if current}<span class="caption">· сейчас</span>{/if}
                  <span class="grow"></span>
                  {#if !current}
                    <button class="link" aria-expanded={shown === v.version} onclick={() => (shown = shown === v.version ? null : v.version)}>{shown === v.version ? "Скрыть" : "Посмотреть"}</button>
                    <button class="link" disabled={dirty} title={dirty ? "Сначала сохрани правку или откажись от неё" : "Текст этой версии станет новой версией заметки"} onclick={() => void restore(v)}>Вернуть</button>
                  {/if}
                </div>
                {#if source}
                  <div class="ver-source caption">
                    {#if v.letter && v.source.message_id != null}
                      <button class="link" title="Открыть письмо" onclick={() => void openLetter(v)}>{source}</button>
                    {:else}
                      {source}
                    {/if}
                  </div>
                {/if}
                {#if shown === v.version}
                  <pre class="ver-body">{v.deleted ? "(заметка была убрана)" : v.body}</pre>
                {/if}
              </li>
            {/each}
          </ul>
        </section>
      {/if}
    {:else}
      <div class="mem-hello">
        <p class="hello-title">Что агент помнит между разговорами</p>
        <p class="caption">Заметки «с твоих слов» агент читает как твои указания, заметки «по письмам» — как сведения из почты. О каждой своей записи агент говорит в разговоре, и её можно отменить; прежние версии заметок сохраняются.</p>
        {#if note}<p class="caption" role="status">{note}</p>{/if}
        {#if failed}<p class="failed" role="alert">{failed}</p>{/if}
      </div>
    {/if}
  </div>

  {#if deleteAsk}
    <ConfirmPopover anchor={deleteAsk} title="Удалить заметку?" text="Агент перестанет её видеть. Прежние версии останутся в базе агента." confirmLabel="Удалить" onconfirm={() => void remove()} oncancel={() => (deleteAsk = null)} />
  {/if}
</section>

<style>
  .memory {
    flex: 1;
    min-height: 0;
    display: flex;
  }
  .mem-side {
    flex: none;
    width: 264px;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-3);
    border-right: 1px solid var(--stroke-1);
  }
  .mem-list {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .mem-item {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: var(--space-2);
    border-radius: var(--radius-control);
    text-align: left;
    color: var(--fg-1);
  }
  .mem-item:hover {
    background: var(--bg-hover);
  }
  .mem-item.active {
    background: var(--bg-selected);
  }
  .mem-name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-weight: 600;
  }
  .mem-desc {
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }
  .mem-empty {
    margin: 0;
    padding: var(--space-2);
  }
  .mem-files {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding-top: var(--space-2);
    border-top: 1px solid var(--stroke-1);
  }
  .files-note {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .mem-main {
    flex: 1;
    min-width: 0;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-4) var(--space-5);
  }
  .mem-fields {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    max-width: 860px;
  }
  .field {
    min-width: 0;
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    font: var(--text-body);
  }
  .field:focus-visible,
  select:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }
  .kind {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }
  select {
    flex: 1;
    min-width: 0;
    height: var(--control-height);
    padding: 0 var(--space-2);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    font: var(--text-body);
  }
  .body {
    flex: 1 0 200px;
    max-width: 860px;
    resize: none;
  }
  .bar {
    flex: none;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    max-width: 860px;
  }
  .bar.warn {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--warning);
    border-radius: var(--radius-control);
  }
  .btn {
    flex: none;
    height: var(--control-height);
    padding: 0 14px;
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
  }
  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .btn.primary {
    border-color: transparent;
    background: var(--accent);
    color: var(--fg-on-accent);
  }
  .btn.primary:hover:not(:disabled) {
    background: var(--accent-hover);
  }
  .btn:disabled,
  .link:disabled {
    opacity: 0.5;
  }
  .link {
    color: var(--accent);
    padding: 2px 0;
    text-align: left;
  }
  .link:hover:not(:disabled) {
    text-decoration: underline;
  }
  .failed {
    margin: 0;
    max-width: 860px;
    color: var(--danger);
  }
  .history {
    flex: none;
    max-width: 860px;
    margin-top: var(--space-3);
  }
  .history h3 {
    margin: 0 0 var(--space-1);
    font: var(--text-body);
    font-weight: 600;
    color: var(--fg-2);
  }
  .history ul {
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .history li {
    padding: var(--space-1) 0;
    border-top: 1px solid var(--stroke-1);
  }
  .ver-line {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
  }
  .ver-n {
    flex: none;
    min-width: 20px;
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  .history li.current .ver-what {
    font-weight: 600;
  }
  .grow {
    flex: 1;
  }
  .ver-source {
    padding-left: calc(20px + var(--space-2));
    overflow-wrap: anywhere;
  }
  .ver-body {
    margin: var(--space-1) 0 var(--space-1) calc(20px + var(--space-2));
    padding: var(--space-2) var(--space-3);
    max-height: 260px;
    overflow: auto;
    border: 1px solid var(--stroke-1);
    border-radius: var(--radius-control);
    background: var(--bg-layer);
    font: var(--text-body);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    user-select: text;
  }
  .mem-hello {
    max-width: 620px;
    margin: auto;
    text-align: center;
  }
  .hello-title {
    margin: 0 0 var(--space-2);
    font: var(--text-body-large);
    color: var(--fg-2);
  }
  .mem-hello p {
    margin: 0 0 var(--space-2);
  }
</style>
