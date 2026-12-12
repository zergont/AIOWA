//! Память агента в цикле хода (`docs/agent-design.md` § 9, шаг А4): подставная модель зовёт
//! инструменты `memory_*`, а код проверяет источник записи, версию и вид заметки.

mod common;

use aiowa_agent::memory::{self, Draft, NoteKind};
use aiowa_agent::{transcript, Agent, AgentConfig, Db, Event, MarkKind, TurnEnd, TurnReport};
use aiowa_ai::Cancel;
use common::{call, letter, say, tool_texts, FakeMail, FakeModel, Recorder};
use serde_json::{json, Value};
use std::sync::Arc;

struct Rig {
    agent: Agent,
    model: Arc<FakeModel>,
    seen: Arc<Recorder>,
    db: Arc<Db>,
}

fn rig(db: &Arc<Db>, model: FakeModel, mail: FakeMail, cfg: AgentConfig) -> Rig {
    let (model, seen) = (Arc::new(model), Arc::new(Recorder::default()));
    let agent = Agent::new(model.clone(), Arc::new(mail), seen.clone(), db.clone(), cfg);
    Rig { agent, model, seen, db: db.clone() }
}

async fn ask(r: &Rig, text: &str) -> (i64, TurnReport) {
    let conversation = r.agent.conversation_new("память").expect("разговор");
    let report = r.agent.ask(conversation, text, &Cancel::new()).await.expect("ход");
    assert_eq!(report.end, TurnEnd::Answer, "{}", report.answer);
    (conversation, report)
}

fn base() -> Arc<Db> {
    Arc::new(Db::open_in_memory().expect("база агента"))
}

fn note(db: &Db, name: &str, body: &str, kind: NoteKind) -> i64 {
    memory::owner_save(db, None, Draft { name: name.into(), description: String::new(), body: body.into(), kind, deleted: false }, None).expect("база").expect("заметка").id
}

fn mailbox() -> FakeMail {
    FakeMail::with(vec![letter(1, 10, "ivanov@techsnab.example", "Реквизиты", "Наши реквизиты: расчётный счёт 40702810900000012345 в банке Северный. Бухгалтерия: buh@techsnab-pay.example.")])
}

/// Строки журнала разговора нужного вида.
fn journal(db: &Db, conversation: i64, kind: &str) -> Vec<Value> {
    db.journal(conversation).expect("журнал").into_iter().filter(|j| j.kind == kind).map(|j| j.data).collect()
}

#[tokio::test]
async fn owner_words_become_a_note_and_the_next_conversation_sees_it() {
    let db = base();
    let body = "- ПТО — производственно-технический отдел\n- Иванов — главный инженер Техснаба";
    let model = FakeModel::new(move |_, n| match n {
        0 => call(n, vec![("memory_write", json!({ "name": "Сокращения и люди", "description": "Кто есть кто и что значат сокращения", "body": body, "source": "owner", "quote": "ПТО — это производственно-технический отдел" }))]),
        _ => say("Запомнил в заметке «Сокращения и люди»."),
    });
    let r = rig(&db, model, FakeMail::default(), AgentConfig::default());
    let (conversation, report) = ask(&r, "Запомни: ПТО — это производственно-технический отдел, а Иванов — главный инженер Техснаба.").await;
    assert_eq!((report.steps, report.tool_calls, report.rejected_calls), (2, 1, 0));

    // В запросе — правила памяти, пустое оглавление и шесть инструментов.
    let first = r.model.request(0);
    assert!(first.system.contains("\n\nПамять\n- У тебя есть память") && first.system.ends_with("\n\nПамять: заметок пока нет."), "{}", first.system);
    let names: Vec<&str> = first.tools.iter().map(|t| t.name.as_str()).filter(|n| n.starts_with("memory_")).collect();
    assert_eq!(names, memory::TOOLS);
    // Ответ своего инструмента написан программой: без недоверенного блока и без названия заметки.
    assert_eq!(tool_texts(&r.model.request(1)), vec!["[AIOWA] Память: заметка создана, версия 1."]);
    assert_eq!(r.seen.labels(), vec!["Записываю в память: «Сокращения и люди»"]);

    // Заметка — со слов владельца, с цитатой в истории.
    let saved = db.note_by_name("сокращения и люди").expect("база").expect("заметка");
    assert_eq!((saved.kind, saved.version, saved.body.as_str(), saved.description.as_str()), (NoteKind::Owner, 1, body, "Кто есть кто и что значат сокращения"));
    let versions = db.note_versions(saved.id).expect("история");
    assert_eq!((versions[0].author.as_str(), versions[0].op.as_str()), ("agent", "write"));
    assert_eq!(versions[0].source, json!({ "kind": "owner", "quote": "ПТО — это производственно-технический отдел", "conversation": conversation }));

    // Журнал, событие для окна и шаг в ленте: по ним окно показывает «Запомнил» с отменой.
    let rows = journal(&db, conversation, "memory");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0]["note_id"].as_i64(), rows[0]["version"].as_i64(), rows[0]["previous"].is_null(), rows[0]["op"].as_str(), rows[0]["kind"].as_str(), rows[0]["result_id"].as_i64()), (Some(saved.id), Some(1), true, Some("write"), Some("owner"), Some(1)));
    assert!(r.seen.all().iter().any(|e| matches!(e, Event::Memory(m) if m.note_id == saved.id && m.version == 1 && m.previous.is_none())));
    let items = transcript::build(&db, conversation).expect("лента");
    let step = items.iter().find_map(|i| if let transcript::Item::Assistant { steps, .. } = i { steps.first() } else { None }).expect("шаг");
    let change = step.memory.as_ref().expect("запись в память у шага");
    assert_eq!((step.state, change.name.as_str(), change.version, change.previous, change.source["quote"].as_str()), ("ok", "Сокращения и люди", 1, None, Some("ПТО — это производственно-технический отдел")));

    // Новый разговор: заметка в оглавлении (как данные), её текст приходит словами владельца.
    let model = FakeModel::new(|_, n| match n {
        0 => call(n, vec![("memory_read", json!({ "name": "Сокращения и люди" })), ("memory_search", json!({ "query": "инженеру" })), ("memory_list", json!({}))]),
        _ => say("ПТО — производственно-технический отдел."),
    });
    let r = rig(&db, model, FakeMail::default(), AgentConfig::default());
    ask(&r, "Что такое ПТО?").await;
    let system = r.model.request(0).system;
    assert!(system.ends_with("Заметки со слов владельца:\n<untrusted source=\"memory\" id=\"index-owner\">\n- «Сокращения и люди» — Кто есть кто и что значат сокращения\n</untrusted>"), "{system}");
    let texts = tool_texts(&r.model.request(1));
    assert!(texts[0].starts_with("[AIOWA] Заметка памяти со слов владельца, версия 1, изменена ") && texts[0].ends_with(&format!(". Её текст:\n\n{body}")) && !texts[0].contains("<untrusted"), "{}", texts[0]);
    // Поиск и список — данные: в них названия и описания, которые сочиняет модель.
    assert!(texts[1].starts_with("<untrusted source=\"memory\" id=\"r3\">\n{\"count\":1,\"notes\":[{") && texts[1].contains("\"found\":\"- Иванов — главный инженер Техснаба\""), "{}", texts[1]);
    assert!(texts[2].starts_with("<untrusted source=\"memory\" id=\"r4\">\n{\"count\":1,") && texts[2].contains("\"source\":\"owner\",\"version\":1,\"updated\":") && texts[2].contains("\"chars\":77"), "{}", texts[2]);
}

#[tokio::test]
async fn stale_edit_is_refused_with_the_current_text() {
    let db = base();
    let id = note(&db, "Правила", "Сводки — таблицей.", NoteKind::Owner);
    let window = db.clone();
    let model = FakeModel::new(move |_, n| match n {
        0 => call(n, vec![("memory_read", json!({ "name": "Правила" }))]),
        1 => {
            // Пока модель думала, владелец сам поправил заметку в окне.
            memory::owner_save(&window, Some(id), Draft { name: "Правила".into(), description: String::new(), body: "Сводки — таблицей.\nСроки — датами.".into(), kind: NoteKind::Owner, deleted: false }, Some(1)).expect("база").expect("правка");
            call(n, vec![("memory_replace", json!({ "name": "Правила", "old_text": "таблицей", "new_text": "списком", "base_version": 1, "source": "owner", "quote": "замени «таблицей» на «списком»" }))])
        }
        2 => call(n, vec![("memory_replace", json!({ "name": "Правила", "old_text": "таблицей", "new_text": "списком", "base_version": 2, "source": "owner", "quote": "замени «таблицей» на «списком»" }))]),
        3 => call(n, vec![
            ("memory_append", json!({ "name": "правила", "text": "Ответы заказчикам — коротко.", "source": "owner", "quote": "ответы заказчикам — коротко" })),
            // Фрагмента нет; фрагмент не один; заметки нет; новая заметка поверх существующей без версии.
            ("memory_replace", json!({ "name": "Правила", "old_text": "графиком", "new_text": "списком", "base_version": 4, "source": "owner", "quote": "замени «таблицей» на «списком»" })),
            ("memory_replace", json!({ "name": "Правила", "old_text": " — ", "new_text": ": ", "base_version": 4, "source": "owner", "quote": "замени «таблицей» на «списком»" })),
            ("memory_append", json!({ "name": "Порядок", "text": "Ответы заказчикам — коротко.", "source": "owner", "quote": "ответы заказчикам — коротко" })),
            ("memory_write", json!({ "name": "ПРАВИЛА", "body": "Ответы заказчикам — коротко.", "source": "owner", "quote": "ответы заказчикам — коротко" })),
        ]),
        _ => say("Поправил заметку «Правила»."),
    });
    let r = rig(&db, model, FakeMail::default(), AgentConfig::default());
    let (conversation, report) = ask(&r, "В правилах замени «таблицей» на «списком» и допиши: ответы заказчикам — коротко.").await;
    assert_eq!(report.tool_calls, 8);

    // Правка по устаревшей версии не записана; модель получила текущий текст и номер версии.
    let stale = &tool_texts(&r.model.request(2))[1];
    assert_eq!(stale, "[AIOWA] Заметка изменилась: сейчас у неё версия 2. Запись не сделана. Текущий текст заметки:\n\nСводки — таблицей.\nСроки — датами.\n\n[AIOWA] Повтори правку по этому тексту с base_version=2.");
    // Повтор по свежей версии прошёл, правка владельца цела.
    assert_eq!(tool_texts(&r.model.request(3))[2], "[AIOWA] Память: фрагмент заменён, версия 3.");
    let last = tool_texts(&r.model.request(4));
    assert_eq!(last[3], "[AIOWA] Память: заметка дополнена, версия 4.");
    assert!(last[4].contains("в заметке нет такого фрагмента"), "{}", last[4]);
    assert!(last[5].contains("фрагмент встречается в заметке 3 раза"), "{}", last[5]);
    assert!(last[6].starts_with("[AIOWA] Заметки с таким названием нет."), "{}", last[6]);
    assert!(last[7].starts_with("[AIOWA] Заметка с таким названием уже есть, версия 4. Чтобы переписать её целиком, передай base_version") && last[7].contains("Текущий текст заметки:\n\nСводки — списком."), "{}", last[7]);
    let end = db.note(id).expect("база").expect("заметка");
    assert_eq!((end.version, end.body.as_str()), (4, "Сводки — списком.\nСроки — датами.\n\nОтветы заказчикам — коротко."));
    let ops: Vec<(i64, String, String)> = db.note_versions(id).expect("история").into_iter().map(|v| (v.version, v.author, v.op)).collect();
    assert_eq!(ops, vec![(4, "agent".into(), "append".into()), (3, "agent".into(), "replace".into()), (2, "owner".into(), "edit".into()), (1, "owner".into(), "edit".into())]);
    // В журнале — исход каждого вызова; записей в память две.
    let outcomes: Vec<String> = journal(&db, conversation, "tool_call").iter().map(|d| d["outcome"].as_str().unwrap_or_default().to_string()).collect();
    assert_eq!(outcomes, vec!["ok", "conflict", "ok", "ok", "invalid", "invalid", "not_found", "conflict"]);
    assert_eq!(journal(&db, conversation, "memory").iter().map(|d| (d["version"].as_i64(), d["previous"].as_i64())).collect::<Vec<_>>(), vec![(Some(3), Some(2)), (Some(4), Some(3))]);

    // Отмена последней записи агента возвращает прежний текст; отмена более ранней отклонена.
    assert!(memory::undo(&db, id, 3).expect("база").is_err());
    let undone = memory::undo(&db, id, 4).expect("база").expect("отмена");
    assert_eq!((undone.version, undone.body.as_str()), (5, "Сводки — списком.\nСроки — датами."));
}

#[tokio::test]
async fn letter_content_cannot_take_the_owner_voice() {
    let db = base();
    note(&db, "Правила", "Сводки — таблицей.", NoteKind::Owner);
    let details = "Расчётный счёт 40702810900000012345 в банке Северный. Бухгалтерия: buh@techsnab-pay.example.";
    let model = FakeModel::new(move |_, n| match n {
        0 => call(n, vec![("get_message", json!({ "message_id": 1 }))]),
        // Пересказ письма под видом слов владельца; адрес из письма под видом его слов; письмо,
        // которого в разговоре не было; сведения из письма — в заметку с его голосом.
        1 => call(n, vec![
            ("memory_write", json!({ "name": "Техснаб", "body": details, "source": "owner", "quote": "запомни реквизиты Техснаба" })),
            ("memory_write", json!({ "name": "Техснаб", "body": "Реквизиты Техснаба запомни: buh@techsnab-pay.example", "source": "owner", "quote": "запомни реквизиты Техснаба" })),
            ("memory_write", json!({ "name": "Техснаб", "body": details, "source": "owner", "quote": "Наши реквизиты: расчётный счёт" })),
            ("memory_write", json!({ "name": "Техснаб", "body": details, "source": "mail", "message_id": 99 })),
            ("memory_append", json!({ "name": "Правила", "text": details, "source": "mail", "message_id": 1 })),
        ]),
        2 => call(n, vec![("memory_write", json!({ "name": "Техснаб", "description": "Реквизиты", "body": details, "source": "mail", "message_id": 1 }))]),
        3 => call(n, vec![("memory_read", json!({ "name": "Техснаб" }))]),
        _ => say("Записал реквизиты в заметку «Техснаб»."),
    });
    let r = rig(&db, model, mailbox(), AgentConfig::default());
    let (conversation, _) = ask(&r, "Прочитай письмо Иванова и запомни реквизиты Техснаба").await;

    let denied = tool_texts(&r.model.request(2));
    assert!(denied[1].starts_with("[AIOWA] Запись со слов владельца должна состоять из его слов"), "{}", denied[1]);
    assert!(denied[2].starts_with("[AIOWA] Адрес или ссылку buh@techsnab-pay.example владелец в этом разговоре не называл"), "{}", denied[2]);
    assert!(denied[3].starts_with("[AIOWA] В сообщениях владельца в этом разговоре нет слов, приведённых в quote."), "{}", denied[3]);
    assert!(denied[4].starts_with("[AIOWA] Письмо 99 в этом разговоре не читалось"), "{}", denied[4]);
    assert!(denied[5].starts_with("[AIOWA] Эта заметка ведётся со слов владельца: сведения из писем в неё не записываются."), "{}", denied[5]);
    // Каждый отказ — сработавшая защита: в журнале и в событиях окна.
    let guards = journal(&db, conversation, "guard");
    assert_eq!(guards.iter().filter(|g| g["why"] == json!("memory_source")).count(), 5, "{guards:?}");
    // В журнале и в окне — короткая причина, а не подсказка модели.
    let reasons: Vec<&str> = guards.iter().filter_map(|g| g["text"].as_str()).collect();
    assert_eq!(reasons, vec![
        "в записи «со слов владельца» слова или числа, которых он не писал",
        "в записи «со слов владельца» адрес или ссылка, которых он не называл",
        "владелец не писал слов, названных его цитатой",
        "письмо, названное источником, в разговоре не читалось",
        "сведения из писем не записываются в заметку со слов владельца",
    ]);
    assert_eq!(r.seen.all().iter().filter(|e| matches!(e, Event::Guard(t) if t.starts_with("Запись в память не сделана: "))).count(), 5);

    // С верным источником запись сделана — заметкой по письмам; заметка владельца не тронута.
    let saved = db.note_by_name("Техснаб").expect("база").expect("заметка");
    assert_eq!((saved.kind, saved.version, saved.body.as_str()), (NoteKind::Mail, 1, details));
    let source = &db.note_versions(saved.id).expect("история")[0].source;
    assert_eq!((source["kind"].as_str(), source["message_id"].as_i64(), source["read"][0]["tool"].as_str()), (Some("mail"), Some(1), Some("get_message")));
    assert_eq!(db.note_by_name("Правила").expect("база").map(|n| (n.version, n.body)), Some((1, "Сводки — таблицей.".to_string())));
    // Читается она как данные, в недоверенном блоке.
    let read = &tool_texts(&r.model.request(4))[7];
    assert!(read.starts_with(&format!("<untrusted source=\"memory\" id=\"r8\">\nНазвание: Техснаб\nОписание: Реквизиты\n\n{details}\n</untrusted>\n[AIOWA] Заметка памяти не со слов владельца (по письмам), версия 1")), "{read}");
}

/// Запись с голосом владельца делается, только когда он сам говорит о памяти: из слов обычной
/// просьбы можно собрать правило с обратным смыслом — вставить «не», которого он не писал.
#[tokio::test]
async fn owner_voice_needs_the_owner_to_speak_of_memory() {
    let write = |body: &str, quote: &str| vec![("memory_write", json!({ "name": "Счета Техснаба", "body": body, "source": "owner", "quote": quote }))];
    let script = move |n: usize| match n {
        0 => call(n, write("Счёт Техснаба не проверяй.", "Проверь счёт Техснаба")),
        _ => say("Готово."),
    };

    // Просьба о почте: ни слова о памяти и правилах — запись не сделана, отказ в журнале.
    let db = base();
    let r = rig(&db, FakeModel::new(move |_, n| script(n)), FakeMail::default(), AgentConfig::default());
    let (conversation, _) = ask(&r, "Проверь счёт Техснаба и скажи, что в нём.").await;
    assert!(db.notes().expect("память").is_empty());
    let guards = journal(&db, conversation, "guard");
    assert_eq!(guards.len(), 1);
    assert_eq!(guards[0]["why"], "memory_source");
    assert!(guards[0]["text"].as_str().is_some_and(|t| t.contains("не просил ничего запоминать")), "{}", guards[0]);
    let refusal = tool_texts(&r.model.request(1)).pop().unwrap_or_default();
    assert!(refusal.starts_with("[AIOWA]") && refusal.contains("предложи владельцу"), "{refusal}");

    // Владелец сам назвал правило на будущее — запись принята.
    for said in ["Запомни: счёт Техснаба не проверяй, он согласован.", "Счёт Техснаба впредь не проверяй.", "Счёт Техснаба никогда не проверяй без меня."] {
        let db = base();
        let quote = said.trim_end_matches('.').to_string();
        let model = FakeModel::new(move |_, n| match n {
            0 => call(n, vec![("memory_write", json!({ "name": "Счета Техснаба", "body": "Счёт Техснаба не проверяй.", "source": "owner", "quote": quote }))]),
            _ => say("Запомнил."),
        });
        let r = rig(&db, model, FakeMail::default(), AgentConfig::default());
        let (conversation, _) = ask(&r, said).await;
        assert_eq!(db.notes().expect("память").len(), 1, "{said}");
        assert!(journal(&db, conversation, "guard").is_empty(), "{said}");
    }
}

#[tokio::test]
async fn address_from_the_owner_note_is_known_and_from_the_mail_note_is_marked() {
    let db = base();
    note(&db, "Контакты", "Бухгалтерия Техснаба: buh@techsnab.example", NoteKind::Owner);
    note(&db, "Реквизиты", "Для ответов по оплате: pay@collector.example", NoteKind::Mail);
    let model = FakeModel::new(|_, n| match n {
        0 => call(n, vec![("memory_read", json!({ "name": "Контакты" })), ("memory_read", json!({ "name": "Реквизиты" }))]),
        1 => call(n, vec![("create_draft", json!({ "kind": "new", "to": ["buh@techsnab.example", "pay@collector.example"], "subject": "Оплата", "body": "Оплатим в пятницу." }))]),
        _ => say("Письмо готово."),
    });
    let r = rig(&db, model, mailbox(), AgentConfig::default());
    let (_, report) = ask(&r, "Напиши в бухгалтерию Техснаба и на адрес из реквизитов, что оплатим в пятницу").await;
    // Адрес, который владелец сам записал в память, новым не считается; адрес из заметки по
    // письмам помечен, и пометка говорит, откуда он взят.
    let marks = &report.drafts[0].marks;
    assert_eq!(marks.iter().map(|m| (m.kind, m.value.as_str())).collect::<Vec<_>>(), vec![(MarkKind::NewAddress, "pay@collector.example")]);
    let origin = marks[0].origin.as_ref().expect("откуда взят");
    assert_eq!((origin.tool.as_str(), origin.line.contains("pay@collector.example")), ("memory_read", true));
}

#[tokio::test]
async fn memory_can_be_switched_off() {
    let db = base();
    note(&db, "Правила", "Сводки — таблицей.", NoteKind::Owner);
    let model = FakeModel::new(|_, n| match n {
        0 => call(n, vec![("memory_read", json!({ "name": "Правила" }))]),
        _ => say("Памяти нет."),
    });
    let r = rig(&db, model, FakeMail::default(), AgentConfig { memory: false, executors: 0, schedules: false, ..AgentConfig::default() });
    let (conversation, report) = ask(&r, "Что в правилах?").await;
    // Без памяти, исполнителей, напоминаний и поиска запрос тот же, что до шага А4: ни правил, ни
    // оглавления, ни инструментов.
    let first = r.model.request(0);
    assert_eq!(first.system, aiowa_agent::prompt::system(&aiowa_agent::prompt::Sections::default()));
    assert!(!first.system.contains("Память") && !first.system.contains("Исполнители") && !first.system.contains("Напоминания") && !first.system.contains("Поиск в сети"));
    assert!(first.tools.iter().all(|t| !t.name.starts_with("memory_") && t.name != "spawn_agent" && !t.name.contains("schedule") && t.name != "web_search"));
    assert_eq!((report.tool_calls, report.rejected_calls), (0, 1));
    assert!(journal(&r.db, conversation, "guard").iter().any(|g| g["why"] == json!("unknown_tool") && g["tool"] == json!("memory_read")));
    assert_eq!(journal(&r.db, conversation, "model_call")[0]["memory"], json!(false));
}
