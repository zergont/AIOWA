<script lang="ts">
  import { onMount, tick, untrack } from "svelte";
  import { api, contactFormOf, errorMessage, isDirectoryList, listDate, onContactsChanged, onOrgChanged, plural, type ComposeRecipient, type ContactForm, type DirectoryPerson, type OrgList, type OrgPerson, type OrgStatus, type PersonalContact } from "../api";
  import { ICON } from "../actions";
  import { CONTACT_ICON, addressLabel, contactCardOpener, copyText, directoryLine, emailKey, emailLabel, phoneLabel, rememberKinds, telHref } from "../contact";
  import { primeOrgPhotos, primePhotos } from "../photos.svelte";
  import Avatar from "./Avatar.svelte";
  import ConfirmPopover from "./ConfirmPopover.svelte";
  import ContactEditor from "./ContactEditor.svelte";

  /**
   * Раздел «Люди» (docs/obkatka.md п. 8): личные контакты ящика из локальной базы — список с
   * поиском и страница контакта (адреса, телефоны, компания, почтовые адреса, заметки, участники
   * группы), создание, правка и удаление контакта (группы — только просмотр и письмо) — и вкладка
   * справочника организации с тем же поиском. Контакты приходят синхронизацией
   * вместе с почтой; событие `contacts-changed` перечитывает список. Карточка справочника у
   * человека — та же, что в письме (через контекст App).
   *
   * Вкладка «Организация» — люди адресного списка сервера с фото: их и фото в полном размере
   * фоновая очередь сама загружает в базу раздела (`org.rs`), вкладка читает только её и сервер
   * не спрашивает; событие `org-changed` перечитывает список по ходу загрузки.
   */
  interface Props {
    /** Раздел на экране: спрятанный не обновляется и не ловит клавиши. */
    visible?: boolean;
    /** Новое письмо адресатам (у группы — всем участникам с адресами). */
    oncompose: (to: ComposeRecipient[]) => void;
    /** Письма от этого адреса — поиск в почте. */
    onsearch: (email: string) => void;
  }
  let { visible = true, oncompose, onsearch }: Props = $props();

  /** Карточка справочника — одна на окно (App); берётся при создании компонента. */
  const openCard = contactCardOpener();

  type Tab = "contacts" | "directory" | "org";
  let tab = $state<Tab>("contacts");
  let query = $state("");
  let contacts = $state<PersonalContact[]>([]);
  let loaded = $state(false);
  let failure = $state<string | null>(null);
  let selectedPk = $state<number | null>(null);
  /** Сколько контактов (и отдельно групп) в списке; остальные — через поиск. */
  const LIST_LIMIT = 1000;
  /** Список обрезан по `LIST_LIMIT` (строка под поиском об этом говорит). */
  let truncated = $state(false);
  /** Папки контактов и общее число (строка под поиском). */
  let total = $state(0);
  let folderNames = $state<string[]>([]);
  let synced = $state(false);

  let dirPeople = $state<DirectoryPerson[]>([]);
  let dirLoading = $state(false);
  let dirError = $state<string | null>(null);
  let dirRequest = 0;
  let dirTimer: ReturnType<typeof setTimeout> | undefined;

  /** «Организация»: состояние загрузки и люди выбранного списка. */
  let org = $state<OrgStatus | null>(null);
  let orgPeople = $state<OrgPerson[]>([]);
  /** Сколько человек подходит под запрос (в списке — они все). */
  let orgFound = $state(0);
  let orgLoaded = $state(false);
  let orgError = $state<string | null>(null);
  let orgPhotoOnly = $state(false);
  let orgSelectedEmail = $state<string | null>(null);
  /** Фото выбранного человека в полном размере. */
  let orgPhoto = $state<string | null>(null);
  /** Идёт смена списка или переключение загрузки. */
  let orgBusy = $state(false);
  let orgRequest = 0;
  let orgTimer: ReturnType<typeof setTimeout> | undefined;
  let orgRefreshTimer: ReturnType<typeof setTimeout> | undefined;

  /** Форма контакта: новый (`pk` null) или правка выбранного. */
  let editor = $state<{ pk: number | null; form: ContactForm } | null>(null);
  let confirmDelete = $state(false);
  let deleting = $state(false);
  let deleteBtn = $state<HTMLButtonElement | null>(null);

  let status = $state<string | null>(null);
  let statusTimer: ReturnType<typeof setTimeout> | undefined;
  let searchEl = $state<HTMLInputElement | null>(null);

  const selected = $derived(contacts.find((c) => c.contact_pk === selectedPk) ?? null);
  const people = $derived(contacts.filter((c) => !c.is_group));
  const groups = $derived(contacts.filter((c) => c.is_group));
  const orgSelected = $derived(orgPeople.find((p) => p.email === orgSelectedEmail) ?? null);
  /** Чьё полное фото показывать: адрес выбранного, если фото у него есть. */
  const orgPhotoOf = $derived(orgSelected?.photo === "present" ? orgSelected.email : null);

  let request = 0;
  async function load() {
    const n = ++request;
    failure = null;
    try {
      // На одну запись больше предела: так видно, что список обрезан.
      const [all, st] = await Promise.all([api.contactsList(query.trim(), LIST_LIMIT + 1), api.contactsStatus()]);
      if (n !== request) return;
      const ppl = all.filter((c) => !c.is_group);
      const grp = all.filter((c) => c.is_group);
      truncated = ppl.length > LIST_LIMIT || grp.length > LIST_LIMIT;
      const list = [...ppl.slice(0, LIST_LIMIT), ...grp.slice(0, LIST_LIMIT)];
      contacts = list;
      total = st.total;
      folderNames = st.folders.map((f) => f.name);
      synced = st.folders.some((f) => f.last_synced_ms != null);
      loaded = true;
      if (selectedPk != null && !list.some((c) => c.contact_pk === selectedPk)) selectedPk = null;
      void primePhotos(list.map((c) => c.email));
    } catch (e) {
      if (n === request) failure = errorMessage(e);
    }
  }

  /** Крестик в поле поиска: запрос пустой, список — снова весь. */
  function clearQuery() {
    query = "";
    onQueryInput();
  }

  let queryTimer: ReturnType<typeof setTimeout> | undefined;
  function onQueryInput() {
    clearTimeout(queryTimer);
    clearTimeout(dirTimer);
    clearTimeout(orgTimer);
    if (tab === "contacts") {
      queryTimer = setTimeout(() => void load(), 120);
    } else if (tab === "directory") {
      dirTimer = setTimeout(() => void searchDirectory(), 300);
    } else {
      orgTimer = setTimeout(() => void loadOrg(), 150);
    }
  }

  /** «Организация»: состояние и люди из базы раздела (сервер не спрашивается). */
  async function loadOrg() {
    const n = ++orgRequest;
    try {
      const [st, got] = await Promise.all([api.orgStatus(), api.orgPeople(query.trim(), orgPhotoOnly)]);
      if (n !== orgRequest) return;
      org = st;
      orgPeople = got.people;
      orgFound = got.total;
      orgLoaded = true;
      orgError = null;
      if (orgSelectedEmail && !got.people.some((p) => p.email === orgSelectedEmail)) orgSelectedEmail = null;
      void primeOrgPhotos(got.people.filter((p) => p.has_thumb).map((p) => p.email));
    } catch (e) {
      if (n === orgRequest) orgError = errorMessage(e);
    }
  }

  /** Очередь что-то загрузила: перечитать список, но не чаще раза в секунду с небольшим. */
  function refreshOrgSoon() {
    if (orgRefreshTimer) return;
    orgRefreshTimer = setTimeout(() => {
      orgRefreshTimer = undefined;
      if (visible && tab === "org") void loadOrg();
    }, 1200);
  }

  async function chooseOrgList(id: string) {
    if (!id || id === org?.list_id) return;
    orgBusy = true;
    try {
      await api.orgSetList(id);
      orgSelectedEmail = null;
      await loadOrg();
    } catch (e) {
      orgError = errorMessage(e);
    } finally {
      orgBusy = false;
    }
  }

  async function setOrgEnabled(enabled: boolean) {
    orgBusy = true;
    try {
      await api.orgSetEnabled(enabled);
      await loadOrg();
    } catch (e) {
      orgError = errorMessage(e);
    } finally {
      orgBusy = false;
    }
  }

  async function openOrgFolder() {
    try {
      await api.orgOpenFolder();
    } catch (e) {
      flash(errorMessage(e));
    }
  }

  function orgListLabel(l: OrgList): string {
    const n = l.total ?? (l.loaded > 0 ? l.loaded : null);
    return n == null ? l.name : `${l.name} · ${n.toLocaleString("ru-RU")}`;
  }

  function orgPersonLine(p: OrgPerson): string {
    return [p.title, p.department, p.company]
      .map((s) => s?.trim())
      .filter(Boolean)
      .join(" · ");
  }

  /** Строка под поиском: сколько людей и фото, что сейчас делает загрузка. */
  const orgSummary = $derived.by(() => {
    const st = org;
    if (!st) return "Загружаю…";
    const n = (x: number) => x.toLocaleString("ru-RU");
    if (!st.lists.length || (!st.people && st.listing)) {
      if (!st.enabled) return "Загрузка выключена: список людей не загружен";
      if (st.activity === "failed") return "Сервер не ответил — повторю через несколько минут";
      if (st.activity === "resting") return "Сервер попросил паузу — продолжу позже";
      // «Жду» — идёт синхронизация почты или окно только что запущено; иначе очередь уже за работой.
      if (st.activity === "waiting" || st.activity === "starting") return "Список людей загрузится после синхронизации почты";
      return "Загружаю список людей с сервера…";
    }
    const parts: string[] = [];
    if (query.trim() || orgPhotoOnly) parts.push(`Найдено: ${n(orgFound)} из ${n(st.people)}`);
    else parts.push(`${n(st.people)} ${plural(st.people, "человек", "человека", "человек")}, с фото ${n(st.with_photo)}`);
    if (st.listing && st.enabled) parts.push(st.total ? `список загружается: ${n(st.people)} из ${n(st.total)}` : "список загружается");
    else if (st.pending > 0 && st.enabled) parts.push(`фото загружаются, осталось ${n(st.pending)}`);
    if (!st.enabled) parts.push("загрузка выключена");
    else if (st.activity === "resting") parts.push("сервер попросил паузу");
    else if (st.activity === "failed") parts.push("сервер не ответил, повторю позже");
    else if (st.activity === "waiting" && (st.listing || st.pending > 0)) parts.push("жду синхронизации почты");
    return parts.join(" · ");
  });

  function orgPhotoNote(p: OrgPerson): string {
    if (p.photo === "present") return p.photo_width && p.photo_height ? `Фото ${p.photo_width}×${p.photo_height}` : "Фото есть";
    if (p.photo === "absent") return "Фото на сервере нет";
    return p.kind === "list" || p.kind === "room" ? "" : "Фото ещё не загружено";
  }

  async function searchDirectory() {
    const q = query.trim();
    const n = ++dirRequest;
    if (q.length < 2) {
      dirPeople = [];
      dirError = null;
      dirLoading = false;
      return;
    }
    dirLoading = true;
    dirError = null;
    try {
      // Сначала кэш справочника (мгновенно), затем сервер.
      const cached = await api.directorySearch(q, 25, true);
      if (n !== dirRequest) return;
      if (cached.people.length) {
        dirPeople = cached.people;
        rememberKinds(cached.people);
        void primePhotos(cached.people.map((p) => p.email));
      }
      const got = await api.directorySearch(q, 25, false);
      if (n !== dirRequest) return;
      dirPeople = got.people;
      dirError = got.error ?? null;
      rememberKinds(got.people);
      void primePhotos(got.people.map((p) => p.email));
    } catch (e) {
      if (n === dirRequest) dirError = errorMessage(e);
    } finally {
      if (n === dirRequest) dirLoading = false;
    }
  }

  function switchTab(t: Tab) {
    if (tab === t) return;
    tab = t;
    clearTimeout(queryTimer);
    clearTimeout(dirTimer);
    clearTimeout(orgTimer);
    // «Организацию» перечитывает эффект ниже: он следит и за вкладкой, и за показом раздела.
    if (t === "contacts") void load();
    else if (t === "directory") void searchDirectory();
    void tick().then(() => searchEl?.focus());
  }

  function flash(text: string) {
    status = text;
    clearTimeout(statusTimer);
    statusTimer = setTimeout(() => (status = null), 3000);
  }

  async function copy(text: string, what: string) {
    flash((await copyText(text)) ? `${what} скопирован` : `Не удалось скопировать ${what.toLowerCase()}`);
  }

  async function call(e: MouseEvent, phone: string) {
    e.preventDefault();
    try {
      await api.openExternal(telHref(phone));
    } catch {
      flash((await copyText(phone)) ? "Номер скопирован" : "Не удалось открыть номер");
    }
  }

  function newContact() {
    editor = { pk: null, form: contactFormOf(null) };
  }

  function editContact(c: PersonalContact) {
    editor = { pk: c.contact_pk, form: contactFormOf(c) };
  }

  /** Контакт Skype — в свои контакты: новый контакт с его полями (копия Skype затем не показывается). */
  function copyToContacts(c: PersonalContact) {
    editor = { pk: null, form: contactFormOf(c) };
  }

  function onSaved(c: PersonalContact) {
    const created = editor?.pk == null;
    editor = null;
    if (tab !== "contacts") switchTab("contacts");
    selectedPk = c.contact_pk;
    flash(created ? "Контакт создан" : "Контакт сохранён");
    void load();
  }

  async function deleteNow(c: PersonalContact) {
    confirmDelete = false;
    deleting = true;
    try {
      await api.contactDelete(c.contact_pk);
      if (selectedPk === c.contact_pk) selectedPk = null;
      flash("Контакт удалён — он в «Удалённых»");
      void load();
    } catch (e) {
      flash(errorMessage(e));
    } finally {
      deleting = false;
    }
  }

  function writeTo(c: PersonalContact, email?: string) {
    const addr = (email ?? c.email ?? "").trim();
    if (!addr) return;
    oncompose([{ name: c.name !== addr ? c.name : null, email: addr }]);
  }

  /** Письмо группе: состав раскрывается в адреса здесь, на клиенте (участники без адреса пропускаются). */
  function writeToGroup(c: PersonalContact) {
    const seen = new Set<string>();
    const members: ComposeRecipient[] = [];
    for (const m of c.item.members) {
      const email = (m.email ?? "").trim();
      if (!email.includes("@") || seen.has(email.toLowerCase())) continue;
      seen.add(email.toLowerCase());
      members.push({ name: m.name?.trim() || null, email });
    }
    if (!members.length) {
      flash("У группы нет участников с адресами");
      return;
    }
    oncompose(members);
  }

  function openDirectoryCard(p: { name?: string | null; email?: string | null }, anchor: HTMLElement) {
    const email = (p.email ?? "").trim();
    if (!email) return;
    openCard?.({ name: p.name?.trim() || null, email }, anchor);
  }

  function addressText(a: { street?: string | null; postal_code?: string | null; city?: string | null; state?: string | null; country?: string | null }): string {
    return [a.street, [a.postal_code, a.city].filter(Boolean).join(" "), a.state, a.country].filter((s) => s && s.trim()).join(", ");
  }
  function birthdayText(ms: number): string {
    return new Date(ms).toLocaleDateString("ru-RU", { day: "numeric", month: "long", year: "numeric" });
  }
  function orgLine(c: PersonalContact): string {
    return [c.item.job_title, c.item.department, c.item.company].filter((s) => s && s.trim()).join(" · ");
  }

  function onListKey(e: KeyboardEvent) {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    if (tab === "org") {
      if (!orgPeople.length) return;
      e.preventDefault();
      const i = orgPeople.findIndex((p) => p.email === orgSelectedEmail);
      const next = e.key === "ArrowDown" ? Math.min(orgPeople.length - 1, i + 1) : Math.max(0, i - 1);
      orgSelectedEmail = orgPeople[next]?.email ?? null;
      void tick().then(() => document.querySelector(".people .row.on")?.scrollIntoView({ block: "nearest" }));
      return;
    }
    if (!contacts.length) return;
    e.preventDefault();
    const i = contacts.findIndex((c) => c.contact_pk === selectedPk);
    const next = e.key === "ArrowDown" ? Math.min(contacts.length - 1, i + 1) : Math.max(0, i - 1);
    selectedPk = contacts[next]?.contact_pk ?? null;
  }

  // Фото участников группы — из кэша справочника (без сети), когда открыта группа.
  $effect(() => {
    const members = selected?.item.members;
    if (members?.length) void primePhotos(members.map((m) => m.email));
  });

  // «Организация» перечитывается из базы раздела при каждом показе вкладки.
  $effect(() => {
    if (visible && tab === "org") untrack(() => void loadOrg());
  });

  // Полное фото выбранного человека — файлом из папки раздела.
  $effect(() => {
    const email = orgPhotoOf;
    orgPhoto = null;
    if (!email) return;
    let stale = false;
    void api
      .orgPhoto(email)
      .then((url) => {
        if (!stale) orgPhoto = url;
      })
      .catch(() => {});
    return () => {
      stale = true;
    };
  });

  // Первый показ — загрузка; дальше список обновляет событие синхронизации.
  let shown = false;
  $effect(() => {
    if (visible && !shown) {
      shown = true;
      untrack(() => void load());
    }
  });

  onMount(() => {
    let off: (() => void) | undefined;
    let offOrg: (() => void) | undefined;
    void onContactsChanged(() => {
      if (tab === "contacts") void load();
    }).then((u) => (off = u));
    void onOrgChanged(() => {
      if (visible && tab === "org") refreshOrgSoon();
    }).then((u) => (offOrg = u));
    return () => {
      off?.();
      offOrg?.();
      clearTimeout(queryTimer);
      clearTimeout(dirTimer);
      clearTimeout(orgTimer);
      clearTimeout(orgRefreshTimer);
      clearTimeout(statusTimer);
    };
  });
</script>

<div class="people">
  <div class="side">
    <div class="segmented tabs" role="tablist" aria-label="Люди">
      <button role="tab" aria-selected={tab === "contacts"} class:on={tab === "contacts"} onclick={() => switchTab("contacts")}>Мои контакты</button>
      <button role="tab" aria-selected={tab === "directory"} class:on={tab === "directory"} onclick={() => switchTab("directory")}>Справочник</button>
      <button role="tab" aria-selected={tab === "org"} class:on={tab === "org"} onclick={() => switchTab("org")}>Организация</button>
    </div>
    <div class="search" class:active={query.length > 0}>
      <svg class="search-icon" width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M10.5 10.5 14 14" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></svg>
      <input type="search" placeholder={tab === "contacts" ? "Имя, адрес, компания, телефон" : tab === "org" ? "Имя, должность, компания, адрес" : "Имя или адрес в справочнике"} bind:value={query} bind:this={searchEl} oninput={onQueryInput} onkeydown={onListKey} autocomplete="off" spellcheck="false" aria-label={tab === "contacts" ? "Поиск по моим контактам" : tab === "org" ? "Поиск по людям организации" : "Поиск по справочнику"} />
      {#if query.length > 0}
        <button type="button" class="search-clear" onmousedown={(e) => e.preventDefault()} onclick={clearQuery} aria-label="Очистить поиск" title="Очистить поиск"><svg width="12" height="12" viewBox="0 0 16 16" aria-hidden="true"><path d="M4 4l8 8M12 4l-8 8" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg></button>
      {/if}
    </div>

    {#if tab === "contacts"}
      <button class="btn new-contact" onclick={newContact} disabled={!folderNames.length}>
        <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3v10M3 8h10" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></svg>
        Новый контакт
      </button>
      <div class="summary caption" role="status">
        {#if failure}
          <span class="error">{failure}</span>
        {:else if !loaded}
          Загружаю контакты…
        {:else if !folderNames.length}
          Папок контактов в ящике не найдено
        {:else if !synced}
          Контакты ещё не загружены с сервера: ждут синхронизации
        {:else if query.trim()}
          Найдено: {truncated ? `больше ${LIST_LIMIT.toLocaleString("ru-RU")}` : contacts.length.toLocaleString("ru-RU")} из {total.toLocaleString("ru-RU")}{truncated ? " · уточните запрос" : ""}
        {:else}
          {total.toLocaleString("ru-RU")} {plural(total, "запись", "записи", "записей")}{folderNames.length > 1 ? ` в ${folderNames.length} папках` : ""}{truncated ? ` · в списке первые ${LIST_LIMIT.toLocaleString("ru-RU")}, остальные — поиском` : ""}
        {/if}
      </div>
      <div class="list" role="listbox" aria-label="Мои контакты" tabindex="-1">
        {#if loaded && !contacts.length && !failure}
          <div class="empty caption">{query.trim() ? "Ничего не найдено" : synced ? "Личных контактов нет" : ""}</div>
        {/if}
        {#if people.length}
          {#if groups.length}<div class="sect caption">Контакты</div>{/if}
          {#each people as c (c.contact_pk)}
            <button type="button" class="row" class:on={c.contact_pk === selectedPk} role="option" aria-selected={c.contact_pk === selectedPk} onclick={() => (selectedPk = c.contact_pk)}>
              <Avatar name={c.name} email={c.email} size={32} />
              <span class="who">
                <span class="name">{c.name}</span>
                {#if c.email || orgLine(c)}<span class="line caption">{c.email || orgLine(c)}</span>{/if}
              </span>
            </button>
          {/each}
        {/if}
        {#if groups.length}
          <div class="sect caption">Группы</div>
          {#each groups as c (c.contact_pk)}
            <button type="button" class="row" class:on={c.contact_pk === selectedPk} role="option" aria-selected={c.contact_pk === selectedPk} onclick={() => (selectedPk = c.contact_pk)}>
              <span class="group-avatar" aria-hidden="true">
                <svg width="16" height="16" viewBox="0 0 16 16"><path d={CONTACT_ICON.people} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
              </span>
              <span class="who">
                <span class="name">{c.name}</span>
                <span class="line caption">{c.item.members.length.toLocaleString("ru-RU")} {plural(c.item.members.length, "участник", "участника", "участников")}</span>
              </span>
            </button>
          {/each}
        {/if}
      </div>
    {:else if tab === "org"}
      <div class="org-bar">
        <select class="org-select" value={org?.list_id ?? ""} onchange={(e) => void chooseOrgList(e.currentTarget.value)} disabled={orgBusy || !org || org.lists.length < 2} aria-label="Адресный список сервера" title="Кого считать организацией: адресный список сервера и сколько в нём записей">
          {#each org?.lists ?? [] as l (l.id)}
            <option value={l.id}>{orgListLabel(l)}</option>
          {/each}
        </select>
        <label class="org-check" title="Показывать только тех, у кого на сервере есть фото"><input type="checkbox" bind:checked={orgPhotoOnly} onchange={() => void loadOrg()} /> С фото</label>
      </div>
      <div class="summary caption" role="status">
        {#if orgError}
          <span class="error">{orgError}</span>
        {:else}
          {orgSummary}
        {/if}
      </div>
      <div class="list" role="listbox" aria-label="Люди организации" tabindex="-1">
        {#if orgLoaded && !orgPeople.length && !orgError && org && org.people > 0}
          <div class="empty caption">Ничего не найдено</div>
        {/if}
        {#each orgPeople as p (p.email)}
          <button type="button" class="row" class:on={p.email === orgSelectedEmail} role="option" aria-selected={p.email === orgSelectedEmail} onclick={() => (orgSelectedEmail = p.email)}>
            {#if p.kind === "list"}
              <span class="group-avatar" aria-hidden="true">
                <svg width="16" height="16" viewBox="0 0 16 16"><path d={CONTACT_ICON.people} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
              </span>
            {:else}
              <Avatar name={p.name} email={p.email} size={32} />
            {/if}
            <span class="who">
              <span class="name">{p.name?.trim() || p.email}</span>
              <span class="line caption">{orgPersonLine(p) || p.email}</span>
            </span>
          </button>
        {/each}
      </div>
      <div class="org-foot caption">
        <label class="org-check" title="Пока AIOWA открыта, она сама загружает людей и их фото с сервера и раз в неделю обновляет их"><input type="checkbox" checked={org?.enabled ?? true} onchange={(e) => void setOrgEnabled(e.currentTarget.checked)} disabled={orgBusy || !org} /> Загружать в фоне</label>
        <button type="button" class="link-btn" onclick={() => void openOrgFolder()} title="Фото в полном размере и catalog.json — каталог «ФИО, должность, фото» для других программ">Папка с фото</button>
      </div>
    {:else}
      <div class="summary caption" role="status">
        {#if dirError}
          <span class="error">{dirError}</span>
        {:else if query.trim().length < 2}
          Введите хотя бы две буквы имени или адреса
        {:else if dirLoading && !dirPeople.length}
          Ищу в справочнике…
        {:else}
          Найдено: {dirPeople.length.toLocaleString("ru-RU")}{#if dirLoading} · уточняю на сервере…{/if}
        {/if}
      </div>
      <div class="list" aria-label="Справочник организации">
        {#if !dirLoading && !dirPeople.length && query.trim().length >= 2 && !dirError}
          <div class="empty caption">Ничего не найдено</div>
        {/if}
        {#each dirPeople as p, i (`${emailKey(p.email)}:${i}`)}
          {@const line = directoryLine(p)}
          <button type="button" class="row" onclick={(e) => openDirectoryCard(p, e.currentTarget)} disabled={!(p.email ?? "").trim()} title={p.email ?? ""} aria-haspopup="dialog">
            {#if isDirectoryList(p)}
              <span class="group-avatar" aria-hidden="true">
                <svg width="16" height="16" viewBox="0 0 16 16"><path d={CONTACT_ICON.people} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
              </span>
            {:else}
              <Avatar name={p.name} email={p.email} size={32} />
            {/if}
            <span class="who">
              <span class="name">{p.name?.trim() || p.email}</span>
              <span class="line caption">{line || p.email || ""}</span>
            </span>
          </button>
        {/each}
      </div>
    {/if}
  </div>

  <div class="detail">
    {#if tab === "contacts" && selected}
      {@const c = selected}
      <div class="head">
        {#if c.is_group}
          <span class="group-avatar big" aria-hidden="true">
            <svg width="28" height="28" viewBox="0 0 16 16"><path d={CONTACT_ICON.people} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
          </span>
        {:else}
          <Avatar name={c.name} email={c.email} size={64} />
        {/if}
        <div class="who">
          <h2 class="title">{c.name}</h2>
          {#if orgLine(c)}<div class="sub">{orgLine(c)}</div>{/if}
          {#if c.skype}
            <span class="badge" title="Только для просмотра: список контактов Skype ведёт сам Skype">Контакт Skype для бизнеса</span>
          {:else}
            <span class="badge">{c.is_group ? "Группа контактов" : "Личный контакт"}</span>
          {/if}
        </div>
        <div class="head-actions">
          {#if c.is_group}
            <button class="btn primary" onclick={() => writeToGroup(c)} disabled={!c.item.members.length}>
              <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={ICON.compose} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>
              Написать группе
            </button>
          {:else}
            <button class="btn primary" onclick={() => writeTo(c)} disabled={!c.email}>
              <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={ICON.compose} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>
              Написать письмо
            </button>
            <button class="btn" onclick={() => c.email && onsearch(c.email)} disabled={!c.email} title="Письма от этого адреса в почте на компьютере">
              <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={CONTACT_ICON.search} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>
              Найти письма
            </button>
            <button class="btn" onclick={(e) => c.email && openDirectoryCard({ name: c.name, email: c.email }, e.currentTarget)} disabled={!c.email} title="Запись справочника организации по этому адресу" aria-haspopup="dialog">В справочнике</button>
            {#if c.skype}
              <button class="btn" onclick={() => copyToContacts(c)} title="Новый личный контакт в «Контактах» с полями этого контакта Skype">Добавить в контакты</button>
            {:else}
              <button class="btn" onclick={() => editContact(c)} disabled={deleting}>Изменить</button>
              <button class="btn danger" bind:this={deleteBtn} onclick={() => (confirmDelete = !confirmDelete)} disabled={deleting} aria-haspopup="dialog" aria-busy={deleting}>Удалить…</button>
              {#if confirmDelete && deleteBtn}
                <ConfirmPopover anchor={deleteBtn} title="Удалить контакт?" text="Он уйдёт в «Удалённые» на сервере — оттуда его можно вернуть в OWA." confirmLabel="Удалить" onconfirm={() => void deleteNow(c)} oncancel={() => (confirmDelete = false)} />
              {/if}
            {/if}
          {/if}
        </div>
      </div>

      <dl class="facts">
        {#each c.item.emails as e, i (`${e.key ?? ""}:${i}`)}
          <div class="fact">
            <dt>{emailLabel(e.key)}</dt>
            <dd class="addr">
              <button class="link-btn" onclick={() => writeTo(c, e.email)} title="Написать на этот адрес">{e.email}</button>
              {#if e.name && e.name !== c.name}<span class="caption"> — {e.name}</span>{/if}
              <button class="icon-btn small" onclick={() => void copy(e.email, "Адрес")} aria-label="Копировать адрес" title="Копировать адрес">
                <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={CONTACT_ICON.copy} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
              </button>
            </dd>
          </div>
        {/each}
        {#each c.item.phones as p, i (`${p.key ?? ""}:${i}`)}
          <div class="fact">
            <dt>{phoneLabel(p.key)}</dt>
            <dd><a class="link" href={telHref(p.number)} onclick={(e) => void call(e, p.number)} title="Позвонить">{p.number}</a></dd>
          </div>
        {/each}
        {#each c.item.im_addresses as im, i (`${im}:${i}`)}
          <div class="fact">
            <dt>{c.skype ? "Skype" : "Мессенджер"}</dt>
            <dd>{im}</dd>
          </div>
        {/each}
        {#if c.item.company}
          <div class="fact"><dt>Компания</dt><dd>{c.item.company}</dd></div>
        {/if}
        {#if c.item.job_title}
          <div class="fact"><dt>Должность</dt><dd>{c.item.job_title}</dd></div>
        {/if}
        {#if c.item.department}
          <div class="fact"><dt>Отдел</dt><dd>{c.item.department}</dd></div>
        {/if}
        {#if c.item.office}
          <div class="fact"><dt>Офис</dt><dd>{c.item.office}</dd></div>
        {/if}
        {#each c.item.addresses as a, i (`${a.key ?? ""}:${i}`)}
          <div class="fact">
            <dt>{addressLabel(a.key)}</dt>
            <dd>{addressText(a)}</dd>
          </div>
        {/each}
        {#if c.birthday_ms != null}
          <div class="fact"><dt>День рождения</dt><dd>{birthdayText(c.birthday_ms)}</dd></div>
        {/if}
        {#if c.item.nickname}
          <div class="fact"><dt>Прозвище</dt><dd>{c.item.nickname}</dd></div>
        {/if}
      </dl>

      {#if c.is_group}
        <div class="section">
          <div class="sect-head caption">Участники: {c.item.members.length.toLocaleString("ru-RU")}</div>
          {#if c.item.members.length}
            <ul class="members">
              {#each c.item.members as m, i (`${emailKey(m.email)}:${i}`)}
                <li>
                  <button class="member" onclick={(e) => openDirectoryCard(m, e.currentTarget)} disabled={!(m.email ?? "").trim()} title={m.email ?? ""} aria-haspopup="dialog">
                    <Avatar name={m.name} email={m.email} size={24} />
                    <span class="member-name">{m.name?.trim() || m.email}</span>
                    {#if m.name?.trim() && m.email}<span class="caption">{m.email}</span>{/if}
                  </button>
                </li>
              {/each}
            </ul>
          {/if}
        </div>
      {/if}

      {#if c.item.notes}
        <div class="section">
          <div class="sect-head caption">Заметки</div>
          <div class="notes">{c.item.notes}</div>
        </div>
      {/if}

      {#if c.modified_ms != null}
        <div class="foot caption">Изменён {listDate(c.modified_ms)}{#if c.item.has_photo} · в OWA есть фото{/if}</div>
      {/if}
      {#if status}<div class="status caption" role="status">{status}</div>{/if}
    {:else if tab === "org" && orgSelected}
      {@const p = orgSelected}
      <div class="head">
        {#if orgPhoto}
          <img class="org-photo" src={orgPhoto} alt="" draggable="false" />
        {:else if p.kind === "list"}
          <span class="group-avatar big" aria-hidden="true">
            <svg width="28" height="28" viewBox="0 0 16 16"><path d={CONTACT_ICON.people} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
          </span>
        {:else}
          <Avatar name={p.name} email={p.email} size={96} />
        {/if}
        <div class="who">
          <h2 class="title">{p.name?.trim() || p.email}</h2>
          {#if orgPersonLine(p)}<div class="sub">{orgPersonLine(p)}</div>{/if}
          {#if orgPhotoNote(p)}<span class="badge">{orgPhotoNote(p)}</span>{/if}
        </div>
        <div class="head-actions">
          <button class="btn primary" onclick={() => oncompose([{ name: p.name?.trim() || null, email: p.email }])}>
            <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={ICON.compose} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>
            Написать письмо
          </button>
          <button class="btn" onclick={() => onsearch(p.email)} title="Письма от этого адреса в почте на компьютере">
            <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={CONTACT_ICON.search} fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" /></svg>
            Найти письма
          </button>
          <button class="btn" onclick={(e) => openDirectoryCard({ name: p.name, email: p.email }, e.currentTarget)} title="Запись справочника организации по этому адресу" aria-haspopup="dialog">В справочнике</button>
        </div>
      </div>

      <dl class="facts">
        <div class="fact">
          <dt>Адрес</dt>
          <dd class="addr">
            <button class="link-btn" onclick={() => oncompose([{ name: p.name?.trim() || null, email: p.email }])} title="Написать на этот адрес">{p.email}</button>
            <button class="icon-btn small" onclick={() => void copy(p.email, "Адрес")} aria-label="Копировать адрес" title="Копировать адрес">
              <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true"><path d={CONTACT_ICON.copy} fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" /></svg>
            </button>
          </dd>
        </div>
        {#if p.business_phone}
          <div class="fact"><dt>Рабочий телефон</dt><dd><a class="link" href={telHref(p.business_phone)} onclick={(e) => void call(e, p.business_phone ?? "")} title="Позвонить">{p.business_phone}</a></dd></div>
        {/if}
        {#if p.mobile_phone}
          <div class="fact"><dt>Мобильный</dt><dd><a class="link" href={telHref(p.mobile_phone)} onclick={(e) => void call(e, p.mobile_phone ?? "")} title="Позвонить">{p.mobile_phone}</a></dd></div>
        {/if}
        {#if p.title}
          <div class="fact"><dt>Должность</dt><dd>{p.title}</dd></div>
        {/if}
        {#if p.department}
          <div class="fact"><dt>Отдел</dt><dd>{p.department}</dd></div>
        {/if}
        {#if p.company}
          <div class="fact"><dt>Компания</dt><dd>{p.company}</dd></div>
        {/if}
        {#if p.office}
          <div class="fact"><dt>Офис</dt><dd>{p.office}</dd></div>
        {/if}
      </dl>
      {#if status}<div class="status caption" role="status">{status}</div>{/if}
    {:else if tab === "org"}
      <div class="placeholder caption">
        Люди из адресного списка сервера с фото. Пока AIOWA открыта, она сама загружает их с сервера и раз в неделю обновляет; фото в полном размере и каталог для других программ лежат в папке — кнопка «Папка с фото» внизу списка.
        {#if status}<div class="status" role="status">{status}</div>{/if}
      </div>
    {:else if tab === "contacts"}
      <div class="placeholder caption">
        {#if loaded && !total && synced}
          В ящике нет личных контактов. Создайте контакт кнопкой «Новый контакт» — или он появится здесь после синхронизации, если создан в OWA или Outlook.
        {:else}
          Выберите контакт слева
        {/if}
      </div>
    {:else}
      <div class="placeholder caption">Справочник организации: найденные люди открываются карточкой с переходом к письму и переписке</div>
    {/if}
  </div>
</div>


{#if editor}
  <ContactEditor contactPk={editor.pk} initial={editor.form} onsaved={onSaved} onclose={() => (editor = null)} />
{/if}
<style>
  .people {
    display: grid;
    grid-template-columns: minmax(280px, 380px) 1fr;
    height: 100%;
    min-height: 0;
  }
  .side {
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-right: 1px solid var(--stroke-1);
    padding: var(--space-3) var(--space-3) 0;
    gap: var(--space-2);
  }
  .tabs {
    align-self: start;
  }
  .new-contact {
    align-self: flex-start;
    margin: 0 0 var(--space-2);
  }
  .search {
    position: relative;
    display: flex;
    align-items: center;
    height: var(--control-height);
    background: var(--bg-layer-alt);
    border: 1px solid var(--stroke-1);
    border-bottom-color: var(--stroke-2);
    border-radius: var(--radius-control);
    transition: border-color var(--dur-fast) var(--ease-in);
  }
  .search:focus-within {
    border-bottom: 2px solid var(--accent);
  }
  .search-icon {
    position: absolute;
    left: 10px;
    color: var(--fg-3);
    pointer-events: none;
  }
  .search input {
    flex: 1;
    height: 100%;
    border: 0;
    outline: 0;
    background: transparent;
    padding: 0 34px 0 32px;
    user-select: text;
  }
  .search-clear {
    position: absolute;
    right: 6px;
    width: 24px;
    height: 24px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-control);
    color: var(--fg-3);
  }
  .search-clear:hover {
    background: var(--bg-hover);
    color: var(--fg-1);
  }
  .search input::placeholder {
    color: var(--fg-3);
  }
  .search input::-webkit-search-cancel-button {
    appearance: none;
  }
  .summary {
    color: var(--fg-3);
    padding: 0 var(--space-1);
    min-height: 16px;
  }
  .org-bar {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }
  .org-select {
    flex: 1;
    min-width: 0;
    height: var(--control-height);
    padding: 0 var(--space-2);
    border: 1px solid var(--stroke-1);
    border-bottom-color: var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    font: inherit;
  }
  .org-select:disabled {
    color: var(--fg-disabled);
  }
  .org-check {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    white-space: nowrap;
    color: var(--fg-2);
  }
  .org-check input {
    margin: 0;
    accent-color: var(--accent);
  }
  .org-foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-3);
    padding: var(--space-2) var(--space-1);
    margin: 0 calc(-1 * var(--space-3));
    padding-left: calc(var(--space-3) + var(--space-1));
    padding-right: calc(var(--space-3) + var(--space-1));
    border-top: 1px solid var(--stroke-1);
  }
  .org-photo {
    flex: none;
    width: 200px;
    height: 200px;
    object-fit: cover;
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    user-select: none;
  }
  .error {
    color: var(--danger, var(--fg-2));
  }
  .list {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    margin: 0 calc(-1 * var(--space-3));
    padding: 0 var(--space-2) var(--space-3);
    outline: none;
  }
  .sect {
    padding: var(--space-2) var(--space-2) 2px;
    color: var(--fg-3);
    text-transform: uppercase;
    letter-spacing: 0.04em;
    font-size: 11px;
  }
  .empty,
  .placeholder {
    color: var(--fg-3);
    padding: var(--space-4) var(--space-3);
    text-align: center;
  }
  .placeholder {
    max-width: 420px;
    margin: 20vh auto 0;
  }
  .row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    min-width: 0;
    padding: 4px var(--space-2);
    border-radius: var(--radius-control);
    text-align: left;
    color: var(--fg-1);
  }
  .row:hover {
    background: var(--bg-hover);
  }
  .row.on {
    background: var(--bg-selected);
  }
  .row:disabled {
    opacity: 0.6;
  }
  .who {
    min-width: 0;
    display: flex;
    flex-direction: column;
    line-height: 16px;
  }
  .name {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  .line {
    color: var(--fg-3);
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  .group-avatar {
    flex: none;
    width: 32px;
    height: 32px;
    border-radius: 50%;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    background: var(--accent-soft);
    color: var(--accent);
  }
  .group-avatar.big {
    width: 64px;
    height: 64px;
  }

  .detail {
    min-width: 0;
    overflow-y: auto;
    padding: var(--space-4) var(--space-5);
    user-select: text;
  }
  .head {
    display: flex;
    align-items: flex-start;
    gap: var(--space-4);
    flex-wrap: wrap;
  }
  .head .who {
    flex: 1;
    min-width: 200px;
  }
  .title {
    margin: 0;
    font: var(--text-body-strong);
    font-size: 20px;
    line-height: 26px;
    overflow-wrap: anywhere;
  }
  .sub {
    margin-top: 2px;
    color: var(--fg-2);
    overflow-wrap: anywhere;
  }
  .badge {
    display: inline-block;
    align-self: flex-start;
    margin-top: var(--space-1);
    font: var(--text-caption);
    line-height: 16px;
    padding: 0 6px;
    border: 1px solid var(--stroke-2);
    border-radius: 9px;
    color: var(--fg-3);
  }
  .head-actions {
    display: flex;
    gap: var(--space-2);
    flex-wrap: wrap;
    align-items: center;
  }
  .facts {
    margin: var(--space-4) 0 0;
    display: grid;
    grid-template-columns: max-content 1fr;
    column-gap: var(--space-4);
    row-gap: var(--space-2);
    max-width: 720px;
  }
  .fact {
    display: contents;
  }
  dt {
    color: var(--fg-3);
    white-space: nowrap;
  }
  dd {
    margin: 0;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .addr {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    flex-wrap: wrap;
  }
  .link-btn {
    color: var(--accent);
    text-align: left;
    overflow-wrap: anywhere;
  }
  .link-btn:hover,
  .link:hover {
    text-decoration: underline;
  }
  .link {
    color: var(--accent);
  }
  .icon-btn {
    width: 24px;
    height: 24px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-control);
    color: var(--fg-3);
  }
  .icon-btn:hover {
    background: var(--bg-hover);
    color: var(--fg-1);
  }
  .section {
    margin-top: var(--space-4);
    max-width: 720px;
  }
  .sect-head {
    color: var(--fg-3);
    margin-bottom: var(--space-1);
  }
  .members {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .member {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    padding: 2px var(--space-2);
    margin-left: calc(-1 * var(--space-2));
    border-radius: var(--radius-control);
    text-align: left;
    color: var(--fg-1);
  }
  .member:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .member-name {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  .notes {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    padding: var(--space-2) var(--space-3);
    background: var(--bg-layer-alt);
    border-radius: var(--radius-control);
  }
  .foot,
  .status {
    margin-top: var(--space-3);
    color: var(--fg-3);
  }
  .btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: var(--control-height);
    padding: 0 14px;
    border: 1px solid var(--stroke-2);
    border-radius: var(--radius-control);
    background: var(--bg-layer-alt);
    color: var(--fg-1);
    white-space: nowrap;
    transition: background var(--dur-fast) var(--ease-in);
  }
  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .btn:active:not(:disabled) {
    background: var(--bg-pressed);
  }
  .btn:disabled {
    color: var(--fg-disabled);
  }
  .btn.primary {
    background: var(--accent);
    border-color: var(--accent);
    color: var(--fg-on-accent);
  }
  .btn.primary:hover:not(:disabled) {
    background: var(--accent-hover);
  }
  .btn.primary:active:not(:disabled) {
    background: var(--accent-pressed);
  }
  .btn.primary:disabled {
    opacity: 0.6;
    color: var(--fg-on-accent);
  }
  .btn.danger {
    color: var(--danger);
  }
</style>
