<script lang="ts">
  /**
   * Окно «Агент» (docs/agent-design.md § 12): слева разговоры, справа лента разговора и поле просьбы.
   *
   * Ход живёт в программе, а не в окне: `agent_ask` запускает его и сразу возвращает номер
   * разговора. Ленту окно читает из базы агента и перечитывает по событиям хода; из событий берётся
   * только то, чего в базе ещё нет, — бегущий текст ответа и секунды ожидания. Поэтому окно, открытое
   * посреди хода или после перезапуска, показывает то же, что показало бы, простояв открытым.
   *
   * Подписи шагов составил код AIOWA, ответ модели — текст (`Markdown.svelte`, без HTML). Какая
   * модель работает, написано в шапке всегда.
   *
   * Запись агента в память стоит в ленте своей строкой: что запомнил, откуда, «Отменить». Сами
   * заметки — в разделе «Память» (`AgentMemory.svelte`).
   */
  import { onMount, tick, untrack } from "svelte";
  import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
  import { api, errorMessage, fullDate, listDate, onAgentEvent, onAgentMemoryChanged, onAgentOpenConversation, onAgentSchedulesChanged, onAgentSettingsChanged, type AgentMemoryChange, type AgentConversation, type AgentConversationView, type AgentEvent, type AgentStatus, type AgentStep, type AgentTarget, type AiPlace } from "../api";
  import { childLine, duration, endText, lettersOf, LETTER_KIND, markOrigin, markText, memoryOf, memorySource, memoryTitle, schedulesOf, scheduleTitle, sourceTargets, stepSize, targetText, turnsOf, hintKey } from "../agent";
  import { ICON } from "../actions";
  import { preventBrowserKeys } from "../hotkeys";
  import AgentMemory from "./AgentMemory.svelte";
  import AgentSchedules from "./AgentSchedules.svelte";
  import ConfirmPopover from "./ConfirmPopover.svelte";
  import Markdown from "./Markdown.svelte";
  import WindowTitleBar from "./WindowTitleBar.svelte";

  const win = (() => {
    try {
      return getCurrentWebviewWindow();
    } catch {
      return null;
    }
  })();

  const PLACE: Record<AiPlace, string> = { local: "этот компьютер", own_server: "свой сервер", cloud: "облако" };
  const EFFORT: Record<string, string> = { low: "неглубокие", medium: "средние", high: "глубокие", xhigh: "очень глубокие", max: "предельные" };
  /** Строк текста письма видно без «Показать текст целиком». */
  const BODY_LINES = 8;

  let status = $state<AgentStatus | null>(null);
  let conversations = $state<AgentConversation[]>([]);
  let listError = $state<string | null>(null);
  /** Открытый разговор; `null` — новый, ещё не начатый. */
  let currentId = $state<number | null>(null);
  let view = $state<AgentConversationView | null>(null);
  let section = $state<"chat" | "instructions" | "memory" | "schedules">("chat");
  /** Заметка, которую раздел «Память» откроет первой: по «Открыть» из ленты. */
  let wantedNote = $state<number | null>(null);
  let input = $state("");
  let sending = $state(false);
  let error = $state<string | null>(null);
  /** Что идёт прямо сейчас в открытом разговоре: шаг модели, с какого времени, бегущий текст, строки программы. */
  let live = $state<{ step: number; since: number; text: string; notes: string[] } | null>(null);
  let now = $state(Date.now());
  /** Раскрытые списки шагов (ключ — номер просьбы) и раскрытые тексты писем. */
  let stepsOpen = $state<Record<string, boolean>>({});
  let bodyOpen = $state<Record<string, boolean>>({});
  let renaming = $state<string | null>(null);
  let deleteAsk = $state<HTMLElement | null>(null);
  let instructions = $state("");
  let instructionsSaved = $state("");
  let instructionsNote = $state<string | null>(null);
  let scroller = $state<HTMLDivElement | null>(null);
  let inputEl = $state<HTMLTextAreaElement | null>(null);
  /** Лента прижата к низу: новое содержимое прокручивает её само. */
  let stick = true;
  let loadSeq = 0;
  /**
   * События, пришедшие, пока просьба ещё отправляется: у нового разговора ход начинается раньше,
   * чем окно узнаёт его номер. Узнав номер, окно проигрывает их заново.
   */
  let early: AgentEvent[] = [];
  let reloadTimer: ReturnType<typeof setTimeout> | null = null;

  const conversation = $derived(view?.conversation ?? null);
  const running = $derived(conversation?.state === "running");
  const turns = $derived(view ? turnsOf(view.items) : []);
  /** В каком ходе письмо показано в последнем виде: блоки того же письма выше — уже история. */
  const letterTurn = $derived.by(() => {
    const last: Record<string, number> = {};
    turns.forEach((t, n) => lettersOf(t.steps).forEach((l) => (last[l.draft_id] = n)));
    return last;
  });
  const title = $derived(section === "instructions" ? "Агент — инструкции" : section === "memory" ? "Агент — память" : section === "schedules" ? "Агент — напоминания" : conversation ? `Агент — ${conversation.title}` : "Агент");
  const canAsk = $derived(!!status?.ready && !running && !sending);
  /** Вызовы инструментов, которые сейчас выполняются: модель в это время ждёт их итогов. */
  const pendingSteps = $derived(running ? (turns.at(-1)?.steps.filter((s) => s.state === "pending").length ?? 0) : 0);
  /** Исполнитель, который сейчас работает по поручению агента. */
  const workingChild = $derived(running ? (turns.at(-1)?.steps.find((s) => s.state === "pending" && s.child?.state === "running")?.child ?? null) : null);
  const liveLine = $derived(
    workingChild
      ? `${childLine(workingChild, true)}, вызовов инструментов: ${workingChild.steps.length}`
      : pendingSteps > 0
      ? `Выполняются шаги: ${pendingSteps}`
      : live
        ? `${live.text ? "Модель пишет ответ" : "Модель думает"}: шаг ${live.step}, ${duration(now - live.since)}`
        : "Ход идёт",
  );
  const modelHint = $derived(
    status?.model
      ? [
          "Эта модель читает письма, которые агент находит по твоей просьбе.",
          status.effort ? `Рассуждения: ${EFFORT[status.effort] ?? status.effort}.` : null,
          status.drafts ? "Готовить письма агенту разрешено." : "Готовить письма агенту не разрешено.",
          status.executors > 0 ? (status.executor_model ? `Тяжёлое чтение агент может поручить исполнителю — модели ${status.executor_model}.` : "Тяжёлое чтение агент может поручить исполнителю — той же модели с чистым контекстом.") : null,
          status.web_search ? "Агенту разрешено искать в сети: каждый запрос виден в шагах разговора." : (status.web_search_problem ?? "Искать в сети агенту не разрешено."),
          "Меняется в настройках, на вкладке «ИИ».",
        ]
          .filter(Boolean)
          .join("\n")
      : "Модель агенту назначается в настройках, на вкладке «ИИ»",
  );

  $effect(() => {
    const t = title;
    void win?.setTitle(t).catch(() => {});
  });

  // Секунды ожидания модели тикают, только пока ход идёт.
  $effect(() => {
    if (!running) return;
    const timer = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(timer);
  });

  async function refreshStatus() {
    try {
      status = await api.agentStatus();
    } catch (e) {
      status = { ready: false, problem: errorMessage(e), profile_name: null, model: null, place: null, drafts: false, effort: null, executors: 0, executor_model: null, web_search: false, web_search_problem: null };
    }
  }

  async function refreshList() {
    try {
      conversations = await api.agentConversations();
      listError = null;
    } catch (e) {
      listError = errorMessage(e);
    }
  }

  /** Перечитать открытый разговор из базы агента. Ответ, опоздавший к смене разговора, отбрасывается. */
  async function reload() {
    const id = currentId;
    if (id == null) return;
    const seq = ++loadSeq;
    try {
      const fresh = await api.agentConversation(id);
      if (seq !== loadSeq || currentId !== id) return;
      view = fresh;
      if (fresh.conversation.state !== "running") live = null;
      await follow();
    } catch (e) {
      if (seq !== loadSeq || currentId !== id) return;
      error = errorMessage(e);
    }
  }

  /** События хода идут пачками (несколько вызовов разом): лента перечитывается один раз. */
  function reloadSoon() {
    if (reloadTimer) return;
    reloadTimer = setTimeout(() => {
      reloadTimer = null;
      void reload();
    }, 80);
  }

  /** Окно снова на виду: письмо за это время могли открыть или отправить, список — измениться. */
  function onFocus() {
    void refreshList();
    if (section === "chat" && currentId != null && !running) reloadSoon();
  }

  async function follow() {
    if (!stick) return;
    await tick();
    scroller?.scrollTo({ top: scroller.scrollHeight });
  }

  function onScroll() {
    if (!scroller) return;
    stick = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 48;
  }

  async function select(id: number | null) {
    section = "chat";
    error = null;
    renaming = null;
    if (id === currentId && view) return;
    currentId = id;
    view = null;
    live = null;
    stick = true;
    loadSeq++;
    if (id != null) await reload();
    await tick();
    inputEl?.focus();
  }

  async function ask() {
    const text = input.trim();
    if (!text || !canAsk) return;
    sending = true;
    error = null;
    try {
      early = [];
      const id = await api.agentAsk(currentId, text);
      input = "";
      stick = true;
      if (id !== currentId) {
        currentId = id;
        view = null;
      }
      const missed = early.filter((e) => e.conversation === id);
      early = [];
      await Promise.all([reload(), refreshList()]);
      missed.forEach(onEvent);
    } catch (e) {
      error = errorMessage(e);
    } finally {
      sending = false;
    }
  }

  async function resume() {
    if (currentId == null || !status?.ready) return;
    error = null;
    try {
      await api.agentContinue(currentId);
      stick = true;
      await Promise.all([reload(), refreshList()]);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  async function stop() {
    if (currentId == null) return;
    try {
      await api.agentCancel(currentId);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  function onEvent(e: AgentEvent) {
    if (e.type === "turn_start" || e.type === "turn_end" || e.type === "failed") void refreshList();
    if (sending && e.conversation !== currentId) early.push(e);
    if (e.conversation !== currentId) return;
    switch (e.type) {
      case "turn_start":
        live = { step: 1, since: Date.now(), text: "", notes: [] };
        reloadSoon();
        break;
      case "thinking":
        // Новое обращение к модели: прежний ответ уже записан в базу и стоит в ленте.
        live = { step: e.step, since: Date.now(), text: "", notes: live?.notes ?? [] };
        now = Date.now();
        break;
      case "text":
        if (live) live.text += e.text;
        void follow();
        break;
      case "changed":
        // Ответ модели с вызовами записан: бегущий текст больше не нужен, он есть в ленте.
        if (live) live.text = "";
        reloadSoon();
        break;
      case "guard":
      case "notice":
        if (live) live.notes = [...live.notes, e.text];
        break;
      case "turn_end":
        live = null;
        reloadSoon();
        break;
      case "failed":
        live = null;
        error = e.error;
        reloadSoon();
        break;
    }
  }

  function onInputKey(e: KeyboardEvent) {
    if (e.key === "Enter" && !e.shiftKey && !e.altKey && !e.isComposing) {
      e.preventDefault();
      void ask();
    }
  }

  // --- разговор: название и удаление --------------------------------------------------------

  async function rename() {
    const text = renaming?.trim();
    const id = currentId;
    renaming = null;
    if (!text || id == null || text === conversation?.title) return;
    try {
      await api.agentConversationRename(id, text);
      await Promise.all([reload(), refreshList()]);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  async function remove() {
    const id = currentId;
    deleteAsk = null;
    if (id == null) return;
    try {
      await api.agentConversationDelete(id);
      await refreshList();
      await select(null);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  // --- шаги и письма --------------------------------------------------------------------------

  async function openTarget(t: AgentTarget) {
    try {
      await api.agentOpenTarget(t.kind, t.id);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  async function openLetter(draftId: string) {
    try {
      await api.composeWindow(draftId, null);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  const stepHint = (s: AgentStep): string => (s.target ? targetHint(s.target) : "");
  function targetHint(t: AgentTarget): string {
    const h = view?.hints[hintKey(t)];
    if (!h) return "";
    return [h.title.trim() || "(без темы)", h.from, h.at_ms != null ? listDate(h.at_ms) : null].filter(Boolean).join(" · ");
  }
  const STATE_WORD: Record<AgentStep["state"], string> = { pending: "идёт", ok: "готово", error: "отказ", rejected: "отклонён", skipped: "не выполнен" };

  // --- память ---------------------------------------------------------------------------------

  function openMemory(note: number | null = null) {
    wantedNote = note;
    section = "memory";
  }

  /** Отменить запись агента: заметка возвращается к тому, что было до неё. */
  async function undoMemory(m: AgentMemoryChange) {
    try {
      await api.agentMemoryUndo(m.note_id, m.version);
      error = null;
    } catch (e) {
      error = errorMessage(e);
    }
    await reload();
  }

  // --- напоминания ----------------------------------------------------------------------------

  function openSchedules() {
    section = "schedules";
  }

  /** Отменить напоминание, поставленное шагом, или вернуть отменённое им. */
  async function setSchedule(id: number, on: boolean) {
    try {
      await (on ? api.agentScheduleRestore(id) : api.agentScheduleCancel(id));
      error = null;
    } catch (e) {
      error = errorMessage(e);
    }
    await reload();
  }

  // --- инструкции -----------------------------------------------------------------------------

  async function openInstructions() {
    section = "instructions";
    instructionsNote = null;
    try {
      instructions = instructionsSaved = await api.agentInstructions();
    } catch (e) {
      instructionsNote = errorMessage(e);
    }
  }

  async function saveInstructions() {
    try {
      await api.agentInstructionsSet(instructions);
      instructionsSaved = instructions.trim();
      instructions = instructionsSaved;
      instructionsNote = "Сохранено: агент учтёт их со следующей просьбы.";
    } catch (e) {
      instructionsNote = errorMessage(e);
    }
  }

  onMount(() => {
    void refreshStatus();
    // Окно открыли щелчком по уведомлению о выполненном напоминании: сразу его разговор.
    const wanted = Number(new URLSearchParams(location.search).get("conversation")) || null;
    void refreshList().then(() => {
      // Разговор, где ход идёт, — сразу на экран: окно могли открыть посмотреть, как дела.
      const active = untrack(() => conversations.find((c) => c.state === "running"));
      if (wanted != null && untrack(() => conversations.some((c) => c.id === wanted))) void select(wanted);
      else if (active && untrack(() => currentId) == null) void select(active.id);
      else inputEl?.focus();
    });
    const offOpen = onAgentOpenConversation((id) => void refreshList().then(() => select(id)));
    // Напоминание поставлено, отменено или сработало: в списке появляется разговор запуска, у строк
    // «Поставил напоминание» меняется «Отменить».
    const offSchedules = onAgentSchedulesChanged(() => {
      void refreshList();
      if (section === "chat" && currentId != null && !running) reloadSoon();
    });
    const offEvent = onAgentEvent(onEvent);
    const offSettings = onAgentSettingsChanged(() => void refreshStatus());
    // Заметку поправили или убрали в разделе «Память»: у строк «Запомнил» меняется «Отменить».
    const offMemory = onAgentMemoryChanged(() => {
      if (section === "chat" && currentId != null) reloadSoon();
    });
    return () => {
      void offEvent.then((f) => f());
      void offSettings.then((f) => f());
      void offMemory.then((f) => f());
      void offOpen.then((f) => f());
      void offSchedules.then((f) => f());
      if (reloadTimer) clearTimeout(reloadTimer);
    };
  });
</script>

<!-- Строка шага; у шага, запустившего исполнителя, — его шаги вложенным списком. `active` — ход,
     которому принадлежит шаг, ещё идёт. -->
{#snippet stepRow(s: AgentStep, active: boolean)}
  {@const hint = stepHint(s)}
  <!-- Вызов без итога в оконченном или оборванном ходе уже не выполнится. -->
  {@const st = s.state === "pending" && !active ? "skipped" : s.state}
  <li class="step s-{st}">
    <span class="mark" aria-hidden="true">{#if st === "pending"}<span class="spinner"></span>{:else if st === "ok"}✓{:else if st === "error"}!{:else}–{/if}</span>
    {#if s.target && st !== "pending"}
      <button class="step-open" onclick={() => void openTarget(s.target!)} title="Открыть">{s.label}{#if hint}<span class="hint">{` — ${hint}`}</span>{/if}</button>
    {:else}
      <span class="step-text" title={s.child ? s.label : undefined}>{s.label}{#if hint}<span class="hint">{` — ${hint}`}</span>{/if}</span>
    {/if}
    <span class="step-meta caption">
      {#if st === "ok"}{stepSize(s)}{:else if st !== "pending"}{STATE_WORD[st]}{/if}
    </span>
    {#if s.note}<span class="step-note caption">{s.note}</span>{/if}
    {#if s.child}
      {@const run = s.child}
      {@const working = active && run.state === "running"}
      <div class="child" aria-label="Шаги исполнителя">
        <p class="child-line caption">{childLine(run, active)}</p>
        {#if run.steps.length}
          <ol class="step-list">
            {#each run.steps as c, i (`${c.call_id}:${i}`)}
              {@render stepRow(c, working)}
            {/each}
          </ol>
        {/if}
      </div>
    {/if}
  </li>
{/snippet}

<svelte:window onkeydowncapture={preventBrowserKeys} onfocus={onFocus} />

<div class="window">
  <WindowTitleBar {title} />
  <div class="layout">
    <nav class="side" aria-label="Разговоры с агентом">
      <button class="new" class:active={section === "chat" && currentId == null} onclick={() => void select(null)}>
        <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={ICON.compose} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" /></svg>
        Новый разговор
      </button>
      <div class="list">
        {#each conversations as c (c.id)}
          <button class="conv" class:active={section === "chat" && currentId === c.id} aria-current={section === "chat" && currentId === c.id ? "true" : undefined} onclick={() => void select(c.id)} title={c.title}>
            <span class="conv-title">{c.title || "Без названия"}</span>
            <span class="conv-meta caption">
              {#if c.schedule != null}<svg class="clock" width="11" height="11" viewBox="0 0 12 12" aria-label="Начат напоминанием"><circle cx="6" cy="6" r="4.6" fill="none" stroke="currentColor" stroke-width="1.1" /><path d="M6 3.4V6l1.8 1.2" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round" /></svg>{/if}
              {#if c.state === "running"}<span class="dot run" aria-hidden="true"></span>идёт{:else if c.state === "interrupted"}<span class="dot stop" aria-hidden="true"></span>прерван{:else}{listDate(c.updated_ms)}{/if}
            </span>
          </button>
        {:else}
          <p class="caption side-empty">{listError ?? "Разговоров пока нет."}</p>
        {/each}
      </div>
      <div class="sections">
        <button class="section-btn" class:active={section === "schedules"} onclick={() => openSchedules()}>Напоминания</button>
        <button class="section-btn" class:active={section === "memory"} onclick={() => openMemory()}>Память</button>
        <button class="section-btn" class:active={section === "instructions"} onclick={() => void openInstructions()}>Инструкции</button>
      </div>
    </nav>

    <main class="main">
      <header class="head">
        {#if section === "instructions"}
          <span class="head-title">Инструкции агенту</span>
        {:else if section === "memory"}
          <span class="head-title">Память агента</span>
        {:else if section === "schedules"}
          <span class="head-title">Напоминания агента</span>
        {:else if conversation && renaming != null}
          <!-- svelte-ignore a11y_autofocus -->
          <input class="rename" bind:value={renaming} autofocus maxlength="80" aria-label="Название разговора" onblur={() => void rename()} onkeydown={(e) => (e.key === "Enter" ? void rename() : e.key === "Escape" ? (renaming = null) : null)} />
        {:else if conversation}
          <button class="head-title as-button" title="Переименовать" onclick={() => (renaming = conversation.title)}>{conversation.title || "Без названия"}</button>
          <button class="icon-btn" aria-label="Удалить разговор" title="Удалить разговор" disabled={running} onclick={(e) => (deleteAsk = e.currentTarget)}>
            <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={ICON.delete} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
          </button>
        {:else}
          <span class="head-title">Новый разговор</span>
        {/if}
        <span class="model caption" class:cloud={status?.place === "cloud"} title={modelHint}>
          {#if status?.model}
            {`Модель: ${status.profile_name} (${status.model}) · ${status.place ? PLACE[status.place] : ""}${status.drafts ? "" : " · письма не готовит"}${status.web_search ? " · ищет в сети" : ""}`}
          {:else if status}
            Модель не назначена
          {/if}
        </span>
      </header>

      {#if section === "instructions"}
        <section class="instructions">
          <p class="caption">Что агенту стоит знать всегда: кто есть кто, сокращения, как тебе отвечать. Этот текст идёт модели в каждой просьбе после правил AIOWA; правила безопасности он не отменяет.</p>
          <textarea class="instr" bind:value={instructions} maxlength="8000" spellcheck="false" aria-label="Инструкции агенту" placeholder="Например: «ГИП — главный инженер проекта. Отвечай коротко, суммы — с НДС и без»."></textarea>
          <div class="instr-bar">
            <button class="btn primary" disabled={instructions.trim() === instructionsSaved} onclick={() => void saveInstructions()}>Сохранить</button>
            <span class="caption">{instructionsNote ?? `${instructions.length} из 8000 знаков`}</span>
          </div>
        </section>
      {:else if section === "memory"}
        <AgentMemory wanted={wantedNote} />
      {:else if section === "schedules"}
        <AgentSchedules ready={!!status?.ready} onopen={(id) => void refreshList().then(() => select(id))} onletter={(id) => void openTarget({ kind: "message", id })} />
      {:else}
        <div class="feed" bind:this={scroller} onscroll={onScroll}>
          {#if currentId == null}
            <div class="hello">
              <p class="hello-title">Попроси найти, сверить или подготовить письмо</p>
              <p class="caption">Агент ищет в почте, читает письма и вложения и отвечает со ссылками на то, что прочитал. Отправить, удалить или переместить письмо он не может: подготовленное письмо отправляешь ты.</p>
            </div>
          {:else if !view}
            <p class="caption pad">{error ? "" : "Открываю разговор…"}</p>
          {:else if conversation?.schedule != null}
            <p class="caption by-schedule">Этот разговор начал не ты: агент выполнил напоминание. <button class="link" onclick={() => openSchedules()}>Напоминания</button></p>
          {/if}

          {#each turns as turn, n (turn.user?.id ?? `t${n}`)}
            {@const key = String(turn.user?.id ?? n)}
            {@const last = n === turns.length - 1}
            {@const active = last && running}
            {@const letters = lettersOf(turn.steps)}
            {@const open = stepsOpen[key] ?? (active || !turn.answer)}
            {#if turn.user}
              <div class="user" title={turn.user.at_ms != null ? fullDate(turn.user.at_ms) : undefined}>{turn.user.text}</div>
            {/if}

            {#if turn.steps.length}
              <section class="steps" aria-label="Шаги агента">
                <button class="steps-head caption" aria-expanded={open} onclick={() => (stepsOpen[key] = !open)}>
                  <svg class="chev" class:open width="10" height="10" viewBox="0 0 12 12" aria-hidden="true"><path d="M4 2.5 7.5 6 4 9.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" /></svg>
                  {`Шаги: ${turn.steps.length}${turn.end?.ms ? ` · ${duration(turn.end.ms)}` : ""}`}
                </button>
                {#if open}
                  <ol class="step-list">
                    {#each turn.steps as s (s.call_id)}
                      {@render stepRow(s, active)}
                    {/each}
                  </ol>
                  {#each turn.remarks as r, i (i)}
                    <p class="remark caption">{r}</p>
                  {/each}
                {/if}
              </section>
            {/if}

            {#each memoryOf(turn.steps) as m (m.call_id)}
              {@const noteNow = view?.notes[m.change.note_id]}
              {@const undone = !!noteNow?.undone.includes(m.change.version)}
              {@const gone = !noteNow || noteNow.deleted}
              {@const fresh = !gone && noteNow.version === m.change.version}
              {@const letter = m.change.source.message_id != null ? view?.hints[`message:${m.change.source.message_id}`] : null}
              <section class="memo" class:old={!fresh} aria-label="Запись в память">
                <div class="memo-text">
                  <span class="memo-title">{memoryTitle(m.change)}</span>
                  <span class="caption">{memorySource(m.change.source, letter)}</span>
                </div>
                <span class="grow"></span>
                {#if undone}
                  <span class="caption">Запись отменена</span>
                  {#if !gone}<button class="link" onclick={() => openMemory(m.change.note_id)}>Открыть</button>{/if}
                {:else if gone}
                  <span class="caption">Заметку потом убрали</span>
                {:else}
                  {#if !fresh}<span class="caption">Потом заметку изменили</span>{/if}
                  <button class="link" onclick={() => openMemory(m.change.note_id)}>Открыть</button>
                  {#if fresh}<button class="btn" title="Вернуть заметку к тому, что было до этой записи" onclick={() => void undoMemory(m.change)}>Отменить</button>{/if}
                {/if}
              </section>
            {/each}

            {#each schedulesOf(turn.steps) as s (s.call_id)}
              {@const stateNow = view?.schedules[s.change.schedule_id]}
              {@const made = s.change.op === "create"}
              <section class="memo" class:old={made ? stateNow !== "active" : stateNow !== "cancelled"} aria-label="Напоминание">
                <div class="memo-text">
                  <span class="memo-title">{scheduleTitle(s.change)}</span>
                  <span class="caption">{s.change.task}</span>
                </div>
                <span class="grow"></span>
                {#if !stateNow}
                  <span class="caption">Напоминание потом удалили</span>
                {:else}
                  {#if made && stateNow === "done"}<span class="caption">Уже сработало</span>{/if}
                  {#if made && stateNow === "cancelled"}<span class="caption">Отменено</span>{/if}
                  {#if !made && stateNow === "active"}<span class="caption">Потом его вернули</span>{/if}
                  <button class="link" onclick={() => openSchedules()}>Открыть</button>
                  {#if made && stateNow === "active"}<button class="btn" title="Напоминание не сработает; вернуть его можно в разделе «Напоминания»" onclick={() => void setSchedule(s.change.schedule_id, false)}>Отменить</button>{/if}
                  {#if !made && stateNow === "cancelled"}<button class="btn" title="Напоминание снова будет ждать срока" onclick={() => void setSchedule(s.change.schedule_id, true)}>Вернуть</button>{/if}
                {/if}
              </section>
            {/each}

            {#each letters as l (l.draft_id)}
              {@const state = view?.drafts[l.draft_id] ?? "gone"}
              {@const sources = sourceTargets(l.sources)}
              {@const old = letterTurn[l.draft_id] !== n}
              <section class="letter" class:marked={l.marks.length > 0 && !old} class:old aria-label={l.updated ? "Письмо исправлено" : "Подготовлено письмо"}>
                <div class="letter-head">
                  <span class="letter-title">{l.updated ? "Письмо исправлено" : "Подготовлено письмо"}</span>
                  <span class="caption">{LETTER_KIND[l.kind] ?? l.kind}</span>
                  <span class="grow"></span>
                  {#if old}
                    <span class="caption">Потом агент его исправил: каким оно стало — ниже</span>
                  {:else if state === "gone"}
                    <span class="caption">Среди ждущих его уже нет: отправлено, сохранено в «Черновики» или удалено</span>
                  {:else}
                    {#if state === "opened"}<span class="caption">Ты его уже открывал</span>{/if}
                    <button class="btn primary" onclick={() => void openLetter(l.draft_id)}>Открыть</button>
                  {/if}
                </div>
                <dl class="letter-fields">
                  <dt>Кому</dt>
                  <dd>
                    {#each l.to as a (a)}<span class="addr" class:warn={l.marks.some((m) => m.kind === "new_address" && a.toLowerCase().includes(m.value.toLowerCase()))}>{a}</span>{:else}—{/each}
                  </dd>
                  {#if l.cc.length}
                    <dt>Копия</dt>
                    <dd>{#each l.cc as a (a)}<span class="addr" class:warn={l.marks.some((m) => m.kind === "new_address" && a.toLowerCase().includes(m.value.toLowerCase()))}>{a}</span>{/each}</dd>
                  {/if}
                  <dt>Тема</dt>
                  <dd>{l.subject || "(без темы)"}</dd>
                  {#if l.attachments.length}
                    <dt>Вложения</dt>
                    <dd>{#each l.attachments as a (a)}<span class="addr" class:warn={l.marks.some((m) => m.kind !== "new_address" && m.value.toLowerCase() === a.toLowerCase())}>{a}</span>{/each}</dd>
                  {/if}
                </dl>
                {#each l.marks as m (m.kind + m.value)}
                  {@const origin = markOrigin(m, view?.hints ?? {})}
                  <p class="mark-line" role="note"><strong>{m.value}</strong>{` — ${markText(m)}.${origin ? ` Откуда: ${origin}.` : ""}`}</p>
                {/each}
                {#if l.body}
                  <div class="letter-body" class:clipped={!bodyOpen[l.draft_id]} style:--lines={BODY_LINES}>{l.body}</div>
                  {#if l.body.split("\n").length > BODY_LINES || l.body.length > 700}
                    <button class="link caption" onclick={() => (bodyOpen[l.draft_id] = !bodyOpen[l.draft_id])}>{bodyOpen[l.draft_id] ? "Свернуть текст" : "Показать текст целиком"}</button>
                  {/if}
                {/if}
                {#if sources.length}
                  <div class="sources caption">
                    <span>Что читалось:</span>
                    {#each sources as t (hintKey(t))}
                      <button class="chip" onclick={() => void openTarget(t)} title={targetHint(t) || "Открыть"}>{targetText(t, view?.hints ?? {})}</button>
                    {/each}
                  </div>
                {/if}
              </section>
            {/each}

            {#if turn.answer}
              <div class="answer"><Markdown source={turn.answer} /></div>
            {/if}

            {#if turn.end}
              <!-- Чем кончился ход, ядро агента само пишет последним сообщением; своя строка — только если его нет. -->
              {@const why = turn.answer ? null : endText(turn.end.end, turn.end.error)}
              {#if why}<p class="end-note" class:bad={turn.end.end !== "step_limit" && turn.end.end !== "cancelled"}>{why}</p>{/if}
              <p class="turn-meta caption">{[turn.end.model, turn.end.steps ? `обращений к модели: ${turn.end.steps}` : null, turn.end.ms ? duration(turn.end.ms) : null].filter(Boolean).join(" · ")}</p>
            {:else if last && conversation?.state === "interrupted"}
              <p class="end-note bad">Ход оборвался вместе с программой на шаге {conversation.step}.</p>
            {:else if !last}
              <!-- Оборванный ход, после которого разговор продолжили: конца у него нет и уже не будет. -->
              <p class="end-note">Ход оборвался вместе с программой; разговор продолжен ниже.</p>
            {/if}
          {/each}

          {#if running}
            <div class="live" aria-live="polite">
              {#if live?.text}
                <div class="answer streaming"><Markdown source={live.text} /></div>
              {/if}
              {#each live?.notes ?? [] as note, i (i)}
                <p class="caption live-note">{note}</p>
              {/each}
              <p class="thinking caption">
                <span class="spinner" aria-hidden="true"></span>
                {liveLine}{view && !view.stoppable ? " · ход запущен не из этого окна" : ""}
              </p>
            </div>
          {:else if conversation?.state === "interrupted" && view}
            <div class="resume">
              <button class="btn" disabled={!status?.ready} onclick={() => void resume()}>Продолжить</button>
              <span class="caption">Агент получит всё, что успел прочитать, и просьбу продолжить.</span>
            </div>
          {/if}
        </div>

        {#if error}
          <div class="error" role="alert">
            <span>{error}</span>
            <button class="link" onclick={() => (error = null)}>Скрыть</button>
          </div>
        {/if}
        {#if status && !status.ready}
          <div class="blocked caption" role="status">{status.problem}</div>
        {/if}

        <form class="ask" onsubmit={(e) => (e.preventDefault(), void ask())}>
          <textarea
            bind:this={inputEl}
            bind:value={input}
            rows="3"
            maxlength="20000"
            disabled={!status?.ready}
            placeholder={running ? "Агент работает: следующую просьбу можно будет отправить, когда он закончит" : "Просьба агенту. Enter — отправить, Shift+Enter — новая строка"}
            aria-label="Просьба агенту"
            onkeydown={onInputKey}
          ></textarea>
          {#if running}
            <button type="button" class="btn" disabled={!view?.stoppable} onclick={() => void stop()}>Остановить</button>
          {:else}
            <button type="submit" class="btn primary" disabled={!canAsk || !input.trim()}>Отправить</button>
          {/if}
        </form>
      {/if}
    </main>
  </div>

  {#if deleteAsk}
    <ConfirmPopover anchor={deleteAsk} title="Удалить разговор?" text="Разговор исчезнет из списка. Подготовленные письма и журнал агента останутся." confirmLabel="Удалить" onconfirm={() => void remove()} oncancel={() => (deleteAsk = null)} />
  {/if}
</div>

<style>
  .window {
    height: 100%;
    display: flex;
    flex-direction: column;
    background: var(--bg-card);
    color: var(--fg-1);
    font: var(--text-body);
  }
  .layout {
    flex: 1;
    min-height: 0;
    display: flex;
  }

  /* --- разговоры --- */
  .side {
    flex: none;
    width: 232px;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding: var(--space-2);
    background: var(--bg-base);
    border-right: 1px solid var(--stroke-1);
  }
  .new,
  .section-btn,
  .conv {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    min-height: var(--control-height);
    padding: 0 var(--space-2);
    border-radius: var(--radius-control);
    text-align: left;
    color: var(--fg-1);
  }
  .new:hover,
  .section-btn:hover,
  .conv:hover {
    background: var(--bg-hover);
  }
  .new.active,
  .section-btn.active,
  .conv.active {
    background: var(--bg-selected);
  }
  .sections {
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding-top: var(--space-1);
    border-top: 1px solid var(--stroke-1);
  }
  .section-btn {
    color: var(--fg-2);
  }
  .list {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .conv {
    /* Строка не сжимается, когда разговоров больше, чем входит в столбец: список прокручивается. */
    flex: none;
    flex-direction: column;
    align-items: stretch;
    gap: 0;
    padding: 4px var(--space-2);
  }
  .conv-title {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .conv-meta {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--fg-3);
  }
  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
  }
  .dot.run {
    background: var(--accent);
  }
  .dot.stop {
    background: var(--warning);
  }
  .clock {
    flex: none;
  }
  .by-schedule {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 0;
  }
  .side-empty {
    padding: var(--space-2);
    color: var(--fg-3);
  }

  /* --- разговор --- */
  .main {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
  }
  .head {
    flex: none;
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-height: 40px;
    padding: 0 var(--space-4);
    border-bottom: 1px solid var(--stroke-1);
  }
  .head-title {
    font: var(--text-body-strong);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .as-button {
    padding: 2px 4px;
    margin-left: -4px;
    border-radius: var(--radius-control);
  }
  .as-button:hover {
    background: var(--bg-hover);
  }
  .rename {
    flex: 1;
    min-width: 0;
    height: 28px;
    padding: 0 var(--space-2);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    font: var(--text-body);
  }
  .icon-btn {
    flex: none;
    width: 28px;
    height: 28px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-control);
    color: var(--fg-3);
  }
  .icon-btn:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--fg-1);
  }
  .icon-btn:disabled {
    color: var(--fg-disabled);
  }
  .model {
    margin-left: auto;
    padding-left: var(--space-3);
    color: var(--fg-3);
    text-align: right;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 80px;
  }
  .model.cloud {
    color: var(--warning);
  }
  .feed {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: var(--space-4) var(--space-5);
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }
  .pad {
    color: var(--fg-3);
  }
  .hello {
    margin: auto;
    max-width: 460px;
    text-align: center;
    color: var(--fg-3);
  }
  .hello-title {
    font: var(--text-body-large);
    color: var(--fg-2);
    margin: 0 0 var(--space-2);
  }
  .user {
    align-self: flex-end;
    max-width: 78%;
    padding: var(--space-2) var(--space-3);
    border-radius: var(--radius-card);
    background: var(--accent-soft);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    user-select: text;
  }
  .answer {
    max-width: 860px;
  }
  .answer.streaming {
    color: var(--fg-2);
  }

  /* --- шаги --- */
  .steps {
    max-width: 860px;
  }
  .steps-head {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 2px 6px 2px 2px;
    border-radius: var(--radius-control);
    color: var(--fg-3);
  }
  .steps-head:hover {
    background: var(--bg-hover);
    color: var(--fg-1);
  }
  .chev {
    transition: transform var(--dur-fast);
  }
  .chev.open {
    transform: rotate(90deg);
  }
  .step-list {
    list-style: none;
    margin: var(--space-1) 0 0;
    padding: 0 0 0 6px;
    border-left: 1px solid var(--stroke-1);
  }
  .step {
    display: grid;
    grid-template-columns: 18px minmax(0, 1fr) auto;
    align-items: baseline;
    column-gap: 6px;
    padding: 1px 0;
    color: var(--fg-2);
  }
  .mark {
    text-align: center;
    color: var(--success);
    font: var(--text-caption);
  }
  .step.s-error .mark,
  .step.s-rejected .mark {
    color: var(--warning);
  }
  .step.s-skipped .mark {
    color: var(--fg-4);
  }
  .step-open {
    text-align: left;
    color: inherit;
    border-radius: 3px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .step-open:hover {
    color: var(--accent);
    text-decoration: underline;
  }
  .step-text {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .hint {
    color: var(--fg-3);
  }
  .step-meta {
    color: var(--fg-4);
    white-space: nowrap;
  }
  .step-note {
    grid-column: 2 / 4;
    color: var(--fg-3);
    user-select: text;
  }
  .child {
    grid-column: 2 / 4;
    margin: 1px 0 var(--space-1);
  }
  .child-line {
    margin: 0;
    color: var(--fg-3);
  }
  .child .step-list {
    margin-top: 1px;
  }
  .remark {
    margin: var(--space-1) 0 0 6px;
    padding-left: var(--space-3);
    color: var(--fg-3);
    white-space: pre-wrap;
    user-select: text;
  }
  .spinner {
    display: inline-block;
    width: 10px;
    height: 10px;
    border: 1.5px solid var(--stroke-2);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
    vertical-align: -1px;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .spinner {
      animation-duration: 3s;
    }
  }

  /* --- письмо --- */
  .letter {
    max-width: 860px;
    padding: var(--space-3);
    border: 1px solid var(--stroke-2);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-card);
    background: var(--bg-layer);
  }
  .letter.marked {
    border-left-color: var(--warning);
  }
  /* Запись в память: строка с источником и отменой. */
  .memo {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
    max-width: 860px;
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--stroke-2);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-card);
    background: var(--bg-layer);
  }
  .memo.old {
    border-left-color: var(--stroke-2);
  }
  .memo-text {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .memo-title {
    font-weight: 600;
  }
  .letter.old {
    border-left-color: var(--stroke-2);
    color: var(--fg-2);
  }
  .letter-head {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    flex-wrap: wrap;
  }
  .letter-title {
    font: var(--text-body-strong);
  }
  .grow {
    flex: 1;
  }
  .letter-fields {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 2px var(--space-3);
    margin: var(--space-2) 0;
  }
  .letter-fields dt {
    color: var(--fg-3);
  }
  .letter-fields dd {
    margin: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 2px 6px;
    overflow-wrap: anywhere;
    user-select: text;
  }
  .addr.warn {
    padding: 0 4px;
    border-radius: 3px;
    box-shadow: inset 0 0 0 1px var(--warning);
  }
  .mark-line {
    margin: 0 0 var(--space-1);
    padding: var(--space-1) var(--space-2);
    border-radius: var(--radius-control);
    box-shadow: inset 0 0 0 1px var(--warning);
    overflow-wrap: anywhere;
    user-select: text;
  }
  .letter-body {
    margin-top: var(--space-2);
    padding: var(--space-2) var(--space-3);
    border-radius: var(--radius-control);
    background: var(--bg-card);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    user-select: text;
  }
  .letter-body.clipped {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: var(--lines);
    line-clamp: var(--lines);
    overflow: hidden;
  }
  .sources {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 6px;
    margin-top: var(--space-2);
    color: var(--fg-3);
  }
  .chip {
    max-width: 320px;
    padding: 0 8px;
    border-radius: 10px;
    font: var(--text-caption);
    line-height: 20px;
    background: var(--bg-hover);
    color: var(--fg-2);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .chip:hover {
    color: var(--accent);
  }
  .link {
    color: var(--accent);
    padding: 2px 0;
  }
  .link:hover {
    text-decoration: underline;
  }

  /* --- итог хода и ход --- */
  .end-note {
    margin: 0;
    color: var(--fg-2);
  }
  .end-note.bad {
    color: var(--danger);
  }
  .turn-meta {
    margin: calc(-1 * var(--space-2)) 0 var(--space-2);
    color: var(--fg-4);
  }
  .live {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  .live-note {
    margin: 0;
    color: var(--fg-3);
  }
  .thinking {
    margin: 0;
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--fg-3);
  }
  .resume {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    color: var(--fg-3);
  }

  /* --- поле просьбы --- */
  .error,
  .blocked {
    flex: none;
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin: 0 var(--space-5);
    padding: var(--space-2) var(--space-3);
    border-radius: var(--radius-control);
    background: var(--bg-layer);
    user-select: text;
  }
  .error {
    color: var(--danger);
    justify-content: space-between;
  }
  .blocked {
    color: var(--fg-2);
    box-shadow: inset 0 0 0 1px var(--stroke-2);
  }
  .ask {
    flex: none;
    display: flex;
    align-items: flex-end;
    gap: var(--space-2);
    padding: var(--space-3) var(--space-5) var(--space-4);
  }
  .ask textarea,
  .instr {
    flex: 1;
    min-width: 0;
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    font: var(--text-body);
    resize: none;
  }
  .ask textarea:focus-visible,
  .instr:focus-visible,
  .rename:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }
  .ask textarea:disabled {
    color: var(--fg-disabled);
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
  .btn:disabled {
    color: var(--fg-disabled);
    background: var(--bg-layer);
    border-color: var(--stroke-1);
  }

  /* --- инструкции --- */
  .instructions {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: var(--space-4) var(--space-5);
    color: var(--fg-2);
  }
  .instructions p {
    margin: 0;
    max-width: 760px;
  }
  .instr {
    flex: 1;
    min-height: 160px;
    max-width: 860px;
  }
  .instr-bar {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    color: var(--fg-3);
  }
</style>
