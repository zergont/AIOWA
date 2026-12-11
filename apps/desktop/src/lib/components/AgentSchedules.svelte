<script lang="ts">
  /**
   * Раздел «Напоминания» окна «Агент» (docs/agent-design.md § 11): что агент сделает сам в
   * назначенное время — разово или по дням недели. Напоминание ставит агент по просьбе в разговоре
   * или владелец здесь; здесь же его можно поправить, отменить, вернуть, удалить и запустить сразу.
   *
   * Напоминания срабатывают, пока AIOWA открыта: пропущенное сработает при следующем запуске, один
   * раз, и агент скажет об опоздании. Итог — разговор в общем списке и уведомление Windows.
   */
  import { onMount } from "svelte";
  import { api, errorMessage, fullDate, listDate, onAgentSchedulesChanged, type AgentSchedule, type AgentScheduleWhen } from "../api";
  import { ALL_DAYS, localInput, runLate, runText, SCHEDULE_STATE, timeInput, timeMinutes, WEEK_DAYS, WORK_DAYS } from "../agent";
  import ConfirmPopover from "./ConfirmPopover.svelte";

  interface Props {
    /** Открыть разговор в окне: запуск напоминания или разговор, где его поставили. */
    onopen: (conversation: number) => void;
    /** Открыть письмо, к которому относится напоминание. */
    onletter: (message: number) => void;
    /** Агент готов к ходу: иначе «Запустить сейчас» не сработает. */
    ready: boolean;
  }
  let { onopen, onletter, ready }: Props = $props();

  interface Form {
    id: number | null;
    task: string;
    kind: "once" | "repeat";
    /** Значение поля `datetime-local`. */
    at: string;
    /** Значение поля `time`. */
    time: string;
    days: number;
  }

  let list = $state<AgentSchedule[]>([]);
  let listError = $state<string | null>(null);
  let loaded = $state(false);
  let form = $state<Form | null>(null);
  let failed = $state<string | null>(null);
  let saving = $state(false);
  let deleteAsk = $state<{ anchor: HTMLElement; id: number } | null>(null);

  const waiting = $derived(list.filter((s) => s.state === "active"));
  const past = $derived(list.filter((s) => s.state !== "active"));
  const taskLeft = $derived(form ? 2000 - form.task.length : 0);

  async function refresh() {
    try {
      list = await api.agentSchedules();
      listError = null;
    } catch (e) {
      listError = errorMessage(e);
    }
    loaded = true;
  }

  /** Новое напоминание: завтра в девять утра — чтобы в поле сразу стояло время в будущем. */
  function blank(): Form {
    const d = new Date();
    d.setDate(d.getDate() + 1);
    d.setHours(9, 0, 0, 0);
    return { id: null, task: "", kind: "once", at: localInput(d.getTime()), time: "09:00", days: WORK_DAYS };
  }

  function edit(s: AgentSchedule) {
    const base = blank();
    form = s.when.kind === "once" ? { ...base, id: s.id, task: s.task, kind: "once", at: localInput(Math.max(s.when.at_ms, Date.now() + 60_000)) } : { ...base, id: s.id, task: s.task, kind: "repeat", time: timeInput(s.when.time_min), days: s.when.days };
    failed = null;
  }

  function whenOf(f: Form): AgentScheduleWhen | string {
    if (f.kind === "once") {
      const at = new Date(f.at).getTime();
      return Number.isFinite(at) ? { kind: "once", at_ms: at } : "Назови дату и время";
    }
    const minutes = timeMinutes(f.time);
    if (minutes == null) return "Назови время суток";
    if ((f.days & ALL_DAYS) === 0) return "Выбери хотя бы один день недели";
    return { kind: "repeat", time_min: minutes, days: f.days & ALL_DAYS };
  }

  async function save() {
    if (!form || saving) return;
    const when = whenOf(form);
    if (typeof when === "string") {
      failed = when;
      return;
    }
    if (!form.task.trim()) {
      failed = "Напиши, что агенту сделать";
      return;
    }
    saving = true;
    try {
      await api.agentScheduleSave({ id: form.id, task: form.task, when });
      form = null;
      failed = null;
      await refresh();
    } catch (e) {
      failed = errorMessage(e);
    } finally {
      saving = false;
    }
  }

  async function act(what: () => Promise<unknown>) {
    try {
      await what();
      failed = null;
    } catch (e) {
      failed = errorMessage(e);
    }
    await refresh();
  }

  async function remove() {
    const ask = deleteAsk;
    deleteAsk = null;
    if (ask) await act(() => api.agentScheduleDelete(ask.id));
  }

  async function runNow(id: number) {
    try {
      onopen(await api.agentScheduleRun(id));
    } catch (e) {
      failed = errorMessage(e);
    }
  }

  onMount(() => {
    void refresh();
    const off = onAgentSchedulesChanged(() => void refresh());
    // Срок настаёт без события: раз в полминуты список перечитывается, чтобы «ждёт» было видно.
    const timer = setInterval(() => void refresh(), 30_000);
    return () => {
      clearInterval(timer);
      void off.then((f) => f());
    };
  });
</script>

<svelte:window onfocus={() => void refresh()} />

{#snippet card(s: AgentSchedule)}
  {@const run = s.last_run}
  {@const late = run ? runLate(run) : null}
  <li class="card" class:past={s.state !== "active"}>
    <div class="card-head">
      <span class="when">{s.when_text}</span>
      <span class="caption">{SCHEDULE_STATE[s.state]}{s.author === "agent" ? " · поставил агент по твоей просьбе" : ""}</span>
    </div>
    <p class="task">{s.task}</p>
    {#if s.letter && s.message_id != null}
      <p class="caption line">К письму: <button class="link" onclick={() => onletter(s.message_id!)}>{[s.letter.title.trim() || "(без темы)", s.letter.from].filter(Boolean).join(" · ")}</button></p>
    {/if}
    {#if s.state === "active" && s.next_ms != null}
      <p class="caption line" class:warn={s.overdue} title={fullDate(s.next_ms)}>
        {s.overdue ? `Срок настал ${listDate(s.next_ms)}: сработает, как только агент будет готов и свободен` : `Ближайший срок: ${fullDate(s.next_ms)}`}
      </p>
    {/if}
    {#if run}
      <p class="caption line">
        {`Последний запуск: ${fullDate(run.started_ms)} — ${runText(run)}${late ? `, с опозданием ${late}` : ""}${run.missed > 0 ? `, пропущено сроков: ${run.missed}` : ""}`}
        {#if run.conversation != null}<button class="link" onclick={() => onopen(run.conversation!)}>Открыть разговор</button>{/if}
      </p>
    {/if}
    <div class="actions">
      <button class="link" disabled={!ready} title={ready ? "Агент выполнит задачу сейчас; срок напоминания не изменится" : "Агент не готов к ходу"} onclick={() => void runNow(s.id)}>Запустить сейчас</button>
      <button class="link" onclick={() => edit(s)}>{s.state === "active" ? "Изменить" : "Поставить заново"}</button>
      {#if s.state === "active"}
        <button class="link" onclick={() => void act(() => api.agentScheduleCancel(s.id))}>Отменить</button>
      {:else if s.state === "cancelled"}
        <button class="link" onclick={() => void act(() => api.agentScheduleRestore(s.id))}>Вернуть</button>
      {/if}
      <button class="link" onclick={(e) => (deleteAsk = { anchor: e.currentTarget, id: s.id })}>Удалить</button>
      {#if s.author === "agent" && s.conversation != null}
        <button class="link" onclick={() => onopen(s.conversation!)}>Разговор, где оно поставлено</button>
      {/if}
    </div>
  </li>
{/snippet}

<section class="schedules" aria-label="Напоминания агента">
  <p class="caption intro">Агент сам вернётся к делу в назначенное время и покажет итог уведомлением и разговором в списке слева. Напоминания срабатывают, пока AIOWA открыта: пропущенное сработает при следующем запуске, один раз. Поставить напоминание можно и в разговоре — «напомни в четверг в 10 проверить оплату».</p>

  {#if form}
    <div class="form" role="group" aria-label={form.id == null ? "Новое напоминание" : "Правка напоминания"}>
      <textarea class="field task-input" bind:value={form.task} maxlength="2000" spellcheck="false" aria-label="Что агенту сделать" placeholder="Что агенту сделать: «Собери сводку новой почты за сутки» или «Проверь, ответил ли заказчик по договору»"></textarea>
      <div class="row">
        <label class="radio"><input type="radio" bind:group={form.kind} value="once" /> Один раз</label>
        <label class="radio"><input type="radio" bind:group={form.kind} value="repeat" /> По дням недели</label>
      </div>
      {#if form.kind === "once"}
        <div class="row">
          <label class="caption" for="schedule-at">Когда</label>
          <input id="schedule-at" class="field" type="datetime-local" bind:value={form.at} />
        </div>
      {:else}
        <div class="row">
          <label class="caption" for="schedule-time">Время</label>
          <input id="schedule-time" class="field" type="time" bind:value={form.time} />
          <span class="days" role="group" aria-label="Дни недели">
            {#each WEEK_DAYS as day, n (day)}
              <label class="day"><input type="checkbox" checked={(form.days & (1 << n)) !== 0} onchange={(e) => (form!.days = e.currentTarget.checked ? form!.days | (1 << n) : form!.days & ~(1 << n))} /> {day}</label>
            {/each}
          </span>
          <button class="link" onclick={() => (form!.days = WORK_DAYS)}>будни</button>
          <button class="link" onclick={() => (form!.days = ALL_DAYS)}>каждый день</button>
        </div>
      {/if}
      <div class="row">
        <button class="btn primary" disabled={saving} onclick={() => void save()}>{form.id == null ? "Поставить" : "Сохранить"}</button>
        <button class="btn" onclick={() => ((form = null), (failed = null))}>Отмена</button>
        <span class="caption">{taskLeft < 200 ? `Осталось знаков: ${taskLeft}` : "По часам этого компьютера"}</span>
      </div>
    </div>
  {:else}
    <div class="row">
      <button class="btn primary" onclick={() => ((form = blank()), (failed = null))}>Новое напоминание</button>
    </div>
  {/if}
  {#if failed}<p class="failed" role="alert">{failed}</p>{/if}

  {#if listError}
    <p class="failed" role="alert">{listError}</p>
  {:else if loaded && list.length === 0}
    <p class="caption">Напоминаний пока нет.</p>
  {/if}

  {#if waiting.length}
    <h3>Ждут срока</h3>
    <ul class="cards">
      {#each waiting as s (s.id)}
        {@render card(s)}
      {/each}
    </ul>
  {/if}
  {#if past.length}
    <h3>Сработавшие и отменённые</h3>
    <ul class="cards">
      {#each past as s (s.id)}
        {@render card(s)}
      {/each}
    </ul>
  {/if}

  {#if deleteAsk}
    <ConfirmPopover anchor={deleteAsk.anchor} title="Удалить напоминание?" text="Вместе с ним уйдёт история его запусков. Разговоры, которые оно начало, останутся в списке." confirmLabel="Удалить" onconfirm={() => void remove()} oncancel={() => (deleteAsk = null)} />
  {/if}
</section>

<style>
  .schedules {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: var(--space-4) var(--space-5);
  }
  .intro,
  .form,
  .cards,
  .failed {
    max-width: 860px;
  }
  .intro {
    margin: 0;
  }
  h3 {
    margin: var(--space-2) 0 0;
    font: var(--text-body-strong);
  }
  .form {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-3);
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-card);
    background: var(--bg-layer);
  }
  .row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-3);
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
  .field:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }
  .task-input {
    min-height: 72px;
    resize: vertical;
  }
  .radio,
  .day {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .days {
    display: inline-flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
  .cards {
    margin: 0;
    padding: 0;
    list-style: none;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  .card {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--stroke-2);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-card);
    background: var(--bg-layer);
  }
  .card.past {
    border-left-color: var(--stroke-2);
  }
  .card-head {
    display: flex;
    align-items: baseline;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
  .when {
    font-weight: 600;
  }
  .task {
    margin: 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .line {
    margin: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    overflow-wrap: anywhere;
  }
  .line.warn {
    color: var(--warning);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-4);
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
    color: var(--danger);
  }
</style>
