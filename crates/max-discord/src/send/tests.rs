use std::collections::VecDeque;
use std::sync::Mutex;

use chrono::{FixedOffset, TimeZone};
use max::conversation::ingest;
use max::inbound::{Chat as InChat, InNode, Inbound, Person, Quote};
use max_core::message::{Draft, DraftNode, Role};
use max_core::segment::Segmenter;
use max_db::Db;
use max_db::ledger::Delivery;
use max_db::platform::ConversationKind;
use serde_json::json;
use sqlx::{SqliteConnection, SqlitePool};

use super::*;
use crate::commands::interactive::ask_components;

const CHANNEL: &str = "channel:1000/1001";

fn offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

/// Creates a test Discord guild channel endpoint with Max registered as the bot.
async fn channel(conn: &mut SqliteConnection) -> Place {
    let me = platform::account(conn, Platform::Discord, "2001", "Max")
        .await
        .unwrap();
    let kind = ConversationKind::Group;
    let endpoint = platform::endpoint(conn, Platform::Discord, CHANNEL, me.identity, kind, None)
        .await
        .unwrap();
    Place {
        conversation: endpoint.conversation,
        kind,
        endpoint: endpoint.id,
        platform: Platform::Discord,
        native_id: CHANNEL.into(),
        me,
        my_name: "Max".into(),
    }
}

/// Mock [`Api`] that records creates, deletes, reactions, and edits, and
/// replays scripted create responses (`Ok(())` assigns sequential IDs).
#[derive(Default)]
struct Recorder {
    answers: Mutex<VecDeque<Result<(), Error>>>,
    created: Mutex<Vec<Create>>,
    deleted: Mutex<Vec<Id<MessageMarker>>>,
    reacted: Mutex<Vec<(Id<MessageMarker>, String)>>,
    updated: Mutex<Vec<(Id<MessageMarker>, Update)>>,
}

impl Api for Recorder {
    fn create<'a>(
        &'a self,
        _: Id<ChannelMarker>,
        message: &'a Create,
    ) -> Answer<'a, Id<MessageMarker>> {
        let mut created = self.created.lock().unwrap();
        created.push(message.clone());
        let id = Id::new(9_000 + created.len() as u64);
        let answer = self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()));
        Box::pin(async move { answer.map(|()| id) })
    }

    fn delete<'a>(&'a self, _: Id<ChannelMarker>, message: Id<MessageMarker>) -> Answer<'a, ()> {
        self.deleted.lock().unwrap().push(message);
        Box::pin(async { Ok(()) })
    }

    fn react<'a>(
        &'a self,
        _: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        emoji: &'a str,
    ) -> Answer<'a, ()> {
        self.reacted
            .lock()
            .unwrap()
            .push((message, emoji.to_owned()));
        Box::pin(async { Ok(()) })
    }

    fn update<'a>(
        &'a self,
        _: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        update: &'a Update,
    ) -> Answer<'a, ()> {
        self.updated.lock().unwrap().push((message, update.clone()));
        Box::pin(async { Ok(()) })
    }
}

struct Setup {
    pool: SqlitePool,
    place: Arc<Place>,
    api: Arc<Recorder>,
}

impl Setup {
    async fn new(pool: SqlitePool) -> Self {
        let mut conn = pool.acquire().await.unwrap();
        let place = Arc::new(channel(&mut conn).await);
        Self {
            pool,
            place,
            api: Arc::default(),
        }
    }

    /// Ingests an inbound message from test user 小明.
    async fn hear(&self) -> Row {
        let mut conn = self.pool.acquire().await.unwrap();
        let inbound = Inbound {
            platform: Platform::Discord,
            chat: InChat {
                native_id: CHANNEL.into(),
                kind: ConversationKind::Group,
            },
            native_id: "5000".into(),
            quote_id: None,
            sender: Person {
                native_user_id: "2002".into(),
                name: "小明".into(),
                role: Some(Role::Member),
            },
            at: Utc.with_ymd_and_hms(2026, 12, 1, 4, 0, 0).unwrap(),
            quote: None,
            nodes: vec![InNode::Node(Node::Text {
                text: "在吗".into(),
            })],
            raw: json!({ "id": "5000" }),
            event: None,
        };
        let committed = ingest::inbound(&mut conn, &self.place, inbound, Utc::now(), offset())
            .await
            .unwrap();
        Arc::unwrap_or_clone(committed.message)
    }

    fn outgoing(&self, message: Row) -> Outgoing {
        Outgoing {
            place: Arc::clone(&self.place),
            message: Arc::new(message),
            receipt: None,
        }
    }

    async fn say(&self, draft: Draft) -> Outgoing {
        let mut conn = self.pool.acquire().await.unwrap();
        let message = ingest::said(
            &mut conn,
            &self.place,
            draft,
            None,
            ingest::By::Max,
            Utc::now(),
            offset(),
        )
        .await
        .unwrap()
        .unwrap();
        self.outgoing(message)
    }

    /// Runs a fresh outbound sender instance over `outgoing` until drained.
    async fn send_all(&self, outgoing: Vec<Outgoing>) {
        let (tx, rx) = mpsc::unbounded_channel();
        for outgoing in outgoing {
            tx.send(outgoing).unwrap();
        }
        drop(tx);
        let api = Arc::clone(&self.api) as Arc<dyn Api>;
        run(
            api,
            Db::from_pool(&self.pool).await,
            None,
            rx,
            Duration::from_secs(5),
        )
        .await;
    }

    fn created(&self) -> Vec<Create> {
        self.api.created.lock().unwrap().clone()
    }

    async fn delivery(&self, message: &Row) -> (Delivery, Option<String>) {
        let mut conn = self.pool.acquire().await.unwrap();
        let row = ledger::row(&mut conn, self.place.conversation, message.id)
            .await
            .unwrap()
            .unwrap();
        let native_id: Option<String> =
            sqlx::query_scalar("select native_id from deliveries where message_id = $1")
                .bind(message.id.get())
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        (row.delivery.unwrap(), native_id)
    }
}

fn said(text: &str) -> Draft {
    Draft {
        reply_to: None,
        nodes: vec![DraftNode::Text { text: text.into() }],
    }
}

/// Verifies that reactions target the native Discord message ID (including
/// the first part of a split bot message).
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_reaction_goes_on_the_message_as_discord_has_it(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let heard = s.hear().await;
    let long = "字".repeat(1500);
    let draft = Draft {
        reply_to: None,
        nodes: vec![DraftNode::Text {
            text: format!("{long}\n{long}"),
        }],
    };
    let said = s.say(draft).await;
    let mine = said.message.clone();
    s.send_all(vec![said]).await;
    let mut conn = s.pool.acquire().await.unwrap();
    let mut reactions = Vec::new();
    for (target, emoji) in [(heard.id, "👍"), (mine.id, "🎉")] {
        let by = ingest::By::Max;
        let row = ingest::react(
            &mut conn,
            &s.place,
            target,
            emoji.into(),
            None,
            by,
            Utc::now(),
            offset(),
        );
        reactions.push(row.await.unwrap().unwrap());
    }
    drop(conn);
    s.send_all(
        reactions
            .iter()
            .cloned()
            .map(|row| s.outgoing(row))
            .collect(),
    )
    .await;
    assert_eq!(
        *s.api.reacted.lock().unwrap(),
        [(Id::new(5000), "👍".into()), (Id::new(9001), "🎉".into())]
    );
    for row in &reactions {
        assert_eq!(s.delivery(row).await, (Delivery::Sent, None));
    }
}

/// Verifies that a long reply with mentions splits across multiple Discord
/// messages (replying on the first part only, deduplicating `allowed_mentions`),
/// maps overflow parts back to the row, and deletes all parts on unsend.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_long_reply_goes_in_parts_and_is_deleted_whole(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let heard = s.hear().await;
    let mut conn = s.pool.acquire().await.unwrap();
    let xiaoming = platform::principals(&mut conn, &[heard.sender.identity])
        .await
        .unwrap()[&heard.sender.identity];
    drop(conn);
    let long = "字".repeat(1500);
    let draft = Draft {
        reply_to: Some(heard.id),
        nodes: vec![
            DraftNode::Mention {
                principal: xiaoming,
            },
            DraftNode::Text { text: " ".into() },
            DraftNode::Mention {
                principal: xiaoming,
            },
            DraftNode::Text {
                text: format!(" 在\n{long}\n{long}"),
            },
        ],
    };
    let outgoing = s.say(draft).await;
    let message = outgoing.message.clone();
    s.send_all(vec![outgoing]).await;
    // Overflow parts resolve back to the same ledger row, and a fresh sender
    // (simulating a restart) deletes every persisted part.
    let mut conn = s.pool.acquire().await.unwrap();
    assert_eq!(
        ledger::by_native_id(&mut conn, s.place.endpoint, "9002")
            .await
            .unwrap(),
        Some(message.id)
    );
    let unsend = ingest::unsend(&mut conn, &s.place, message.id, None, Utc::now(), offset())
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    s.send_all(vec![s.outgoing(unsend.clone())]).await;

    let created = s.created();
    assert_eq!(created.len(), 2);
    let id = message.id.get();
    assert_eq!(
        created[0],
        Create {
            content: format!("<@2002> <@2002> 在\n{long}"),
            components: Vec::new(),
            nonce: format!("{id}.0"),
            enforce_nonce: true,
            message_reference: Some(Reference {
                message_id: "5000".into(),
                fail_if_not_exists: false,
            }),
            allowed_mentions: AllowedMentions {
                parse: Vec::new(),
                users: vec!["2002".into()],
                replied_user: true,
            },
            flags: None,
            attachments: Vec::new(),
            files: Vec::new(),
        }
    );
    assert_eq!(created[1].content, long);
    assert_eq!(created[1].nonce, format!("{id}.1"));
    assert_eq!(created[1].message_reference, None);
    assert_eq!(
        s.delivery(&message).await,
        (Delivery::Sent, Some("9001".into()))
    );
    assert_eq!(
        *s.api.deleted.lock().unwrap(),
        [Id::new(9_001), Id::new(9_002)]
    );
    assert_eq!(s.delivery(&unsend).await, (Delivery::Sent, None));
}

/// Verifies in-place editing of a multi-part program message: preserves the
/// original unit attribution, deletes surplus trailing parts, and rejects edits
/// that require more parts than originally delivered.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn an_edit_changes_the_parts_in_place(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let program = |via, unit: &str| ingest::By::Program {
        via: Some(via),
        quiet: false,
        unit: Some(unit.into()),
        level: None,
        title: None,
        components: None,
    };
    let long = "字".repeat(1500);
    let mut conn = s.pool.acquire().await.unwrap();
    let message = ingest::said(
        &mut conn,
        &s.place,
        said(&format!("{long}\n{long}")),
        None,
        program(Via::Say, "nightly.service"),
        Utc::now(),
        offset(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(conn);
    s.send_all(vec![s.outgoing(message.clone())]).await;
    let edit = |text: String| {
        let s = &s;
        let id = message.id;
        async move {
            let mut conn = s.pool.acquire().await.unwrap();
            let by = program(Via::EditMessage, "app.service");
            ingest::edited(
                &mut conn,
                &s.place,
                id,
                said(&text),
                by,
                Utc::now(),
                offset(),
            )
            .await
            .unwrap()
            .unwrap()
        }
    };
    let short = edit("短了".into()).await;
    let too_long = edit(format!("{long}\n{long}\n{long}")).await;
    s.send_all(vec![
        s.outgoing(short.clone()),
        s.outgoing(too_long.clone()),
    ])
    .await;

    assert_eq!(s.created().len(), 2);
    let updated = s.api.updated.lock().unwrap().clone();
    assert_eq!(
        updated,
        [(
            Id::new(9_001),
            Update {
                content: Some("-# from nightly.service\n短了".into()),
                components: None,
                allowed_mentions: AllowedMentions {
                    parse: Vec::new(),
                    users: Vec::new(),
                    replied_user: false,
                },
            }
        )]
    );
    assert_eq!(*s.api.deleted.lock().unwrap(), [Id::new(9_002)]);
    let mut conn = s.pool.acquire().await.unwrap();
    let parts = ledger::delivery_parts(&mut conn, message.id, s.place.endpoint);
    assert!(parts.await.unwrap().is_empty());
    drop(conn);
    assert_eq!(s.delivery(&short).await, (Delivery::Sent, None));
    assert_eq!(s.delivery(&too_long).await.0, Delivery::Failed);
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn editing_a_level_notice_keeps_its_container_and_accent_color(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let mut conn = s.pool.acquire().await.unwrap();
    let notice = ingest::said(
        &mut conn,
        &s.place,
        said("进行中"),
        None,
        ingest::By::Program {
            via: Some(Via::Say),
            quiet: false,
            unit: Some("backup.service".into()),
            level: Some(ingest::Level::Ok),
            title: None,
            components: None,
        },
        Utc::now(),
        offset(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(conn);
    s.send_all(vec![s.outgoing(notice.clone())]).await;

    let mut conn = s.pool.acquire().await.unwrap();
    let edited = ingest::edited(
        &mut conn,
        &s.place,
        notice.id,
        said("已完成"),
        ingest::By::Program {
            via: Some(Via::EditMessage),
            quiet: false,
            unit: Some("backup.service".into()),
            level: None,
            title: None,
            components: None,
        },
        Utc::now(),
        offset(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(conn);
    s.send_all(vec![s.outgoing(edited.clone())]).await;

    let updated = s.api.updated.lock().unwrap().clone();
    assert_eq!(
        updated,
        [(
            Id::new(9_001),
            Update {
                content: None,
                components: Some(vec![json!({
                    "type": 17,
                    "accent_color": 0x22_C5_5E,
                    "components": [
                        { "type": 10, "content": "已完成" },
                        { "type": 10, "content": "-# from backup.service" }
                    ]
                })]),
                allowed_mentions: AllowedMentions {
                    parse: Vec::new(),
                    users: Vec::new(),
                    replied_user: false,
                },
            }
        )]
    );
    assert_eq!(s.delivery(&edited).await, (Delivery::Sent, None));
}

/// Verifies nonce-based retry on [`Error::Lost`]: retries once with the same
/// nonce, and records `Delivery::Unknown` if the retry also loses its response.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_lost_answer_is_asked_again_by_nonce(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let lost = || Err(Error::Lost("timed out".into()));
    s.api
        .answers
        .lock()
        .unwrap()
        .extend([lost(), Ok(()), lost(), lost()]);
    let first = s.say(said("一")).await;
    let (receipt, told) = tokio::sync::oneshot::channel();
    let second = Outgoing {
        receipt: Some(receipt),
        ..s.say(said("二")).await
    };
    let (one, two) = (first.message.clone(), second.message.clone());
    s.send_all(vec![first, second]).await;
    let nonces: Vec<_> = s.created().into_iter().map(|create| create.nonce).collect();
    let (one_id, two_id) = (one.id.get(), two.id.get());
    assert_eq!(
        nonces,
        [
            format!("{one_id}.0"),
            format!("{one_id}.0"),
            format!("{two_id}.0"),
            format!("{two_id}.0"),
        ]
    );
    assert_eq!(
        s.delivery(&one).await,
        (Delivery::Sent, Some("9002".into()))
    );
    assert_eq!(s.delivery(&two).await, (Delivery::Unknown, None));
    let told = told.await.unwrap().unwrap_err().to_string();
    assert!(told.starts_with("Discord never answered"), "{told}");
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_row_that_went_out_in_part_is_said(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    s.api.answers.lock().unwrap().extend([
        Ok(()),
        Err(Error::Refused {
            status: 400,
            code: 50_035,
            message: "Invalid Form Body".into(),
        }),
    ]);
    let long = "字".repeat(1500);
    let (receipt, told) = tokio::sync::oneshot::channel();
    let outgoing = Outgoing {
        receipt: Some(receipt),
        ..s.say(said(&format!("{long}\n{long}"))).await
    };
    let message = outgoing.message.clone();
    s.send_all(vec![outgoing]).await;
    assert_eq!(
        s.delivery(&message).await,
        (Delivery::Sent, Some("9001".into()))
    );
    assert_eq!(told.await.unwrap().unwrap(), message.id);
}

/// Verifies that a structured program notice renders as a Components V2
/// container with level accent color, title, unit footer, and resolved mentions.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn structured_program_notice_goes_out_as_a_card(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let heard = s.hear().await;
    let mut conn = s.pool.acquire().await.unwrap();
    let xiaoming = platform::principals(&mut conn, &[heard.sender.identity])
        .await
        .unwrap()[&heard.sender.identity];
    let draft = Draft {
        reply_to: None,
        nodes: vec![
            DraftNode::Mention {
                principal: xiaoming,
            },
            DraftNode::Text {
                text: " 备份完成\n\n---\n\n共 41.0G".into(),
            },
        ],
    };
    let by = ingest::By::Program {
        via: Some(max_core::render::Via::Say),
        quiet: true,
        unit: Some("backup.service".into()),
        level: Some(ingest::Level::Ok),
        title: Some("每日备份".into()),
        components: None,
    };
    let message = ingest::said(&mut conn, &s.place, draft, None, by, Utc::now(), offset())
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert_eq!(
        max_core::render::Render {
            people: &std::collections::BTreeMap::new(),
            offset: offset(),
        }
        .body(&message),
        "每日备份 ⏎ @小明 备份完成 ⏎  ⏎ --- ⏎  ⏎ 共 41.0G"
    );
    s.send_all(vec![Outgoing {
        place: Arc::clone(&s.place),
        message: Arc::new(message),
        receipt: None,
    }])
    .await;

    let created = s.created();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].content, "");
    assert_eq!(
        created[0].flags,
        Some(IS_COMPONENTS_V2 | SUPPRESS_NOTIFICATIONS)
    );
    assert_eq!(created[0].allowed_mentions.users, vec!["2002"]);
    assert_eq!(
        created[0].components,
        vec![json!({
            "type": 17,
            "accent_color": 0x22_C5_5E,
            "components": [
                { "type": 10, "content": "### 每日备份" },
                { "type": 10, "content": "<@2002> 备份完成\n\n-# ────────────────\n\n共 41.0G" },
                { "type": 10, "content": "-# from backup.service" },
            ]
        })]
    );
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_question_s_options_go_out_as_its_controls(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let options = vec!["保留 7 天".to_owned(), "全部归档".to_owned()];
    let question = Draft {
        reply_to: None,
        nodes: vec![
            DraftNode::Text {
                text: "旧备份怎么处理？".into(),
            },
            DraftNode::Ask {
                options: options.clone(),
            },
        ],
    };
    let outgoing = s.say(question).await;
    let asked = outgoing.message.id;
    s.send_all(vec![outgoing]).await;
    let created = s.created();
    assert_eq!(created.len(), 1);
    let controls = |message| {
        let rows = ask_components(message, &options, None);
        rows.iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect::<Vec<_>>()
    };
    let text = json!({ "type": 10, "content": "旧备份怎么处理？" });
    let laid = std::iter::once(text)
        .chain(controls(asked))
        .collect::<Vec<_>>();
    assert_eq!(
        (created[0].content.as_str(), &created[0].components),
        ("", &laid)
    );
    assert_eq!(created[0].flags, Some(IS_COMPONENTS_V2));

    // Bot replies do not answer the question; external user replies do.
    let mut conn = s.pool.acquire().await.unwrap();
    let card = ledger::ask_card(&mut conn, s.place.endpoint, asked)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((&card.options, &card.answer), (&options, &None));
    let again = s
        .say(Draft {
            reply_to: Some(asked),
            nodes: vec![DraftNode::Text {
                text: "选一个吧".into(),
            }],
        })
        .await;
    s.send_all(vec![again]).await;
    let answer = Inbound {
        platform: Platform::Discord,
        chat: InChat {
            native_id: CHANNEL.into(),
            kind: ConversationKind::Group,
        },
        native_id: "5001".into(),
        quote_id: None,
        sender: Person {
            native_user_id: "2002".into(),
            name: "小明".into(),
            role: Some(Role::Member),
        },
        at: Utc.with_ymd_and_hms(2026, 12, 1, 4, 1, 0).unwrap(),
        quote: Some(Quote {
            quote_id: Some(card.native_id.clone()),
            ..Quote::default()
        }),
        nodes: vec![InNode::Node(Node::Text {
            text: "保留 7 天".into(),
        })],
        raw: json!({}),
        event: None,
    };
    ingest::inbound(&mut conn, &s.place, answer, Utc::now(), offset())
        .await
        .unwrap();
    let card = ledger::ask_card(&mut conn, s.place.endpoint, asked)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(card.answer.as_deref(), Some("5001"));

    // When `[ask: …]` follows a blank line, the segmenter emits it as its own
    // row, which renders as standalone controls without text.
    let mut segmenter = Segmenter::new(Default::default());
    let mut segments = segmenter.push("旧备份怎么处理？\n\n[ask: 保留 7 天 | 全部归档]");
    segments.extend(segmenter.finish());
    let alone = s.say(segments.pop().unwrap().draft).await;
    let asked = alone.message.id;
    s.send_all(vec![alone]).await;
    let created = s.created();
    let last = created.last().unwrap();
    assert_eq!(
        (last.content.as_str(), &last.components),
        ("", &controls(asked))
    );
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn components_v2_sets_flag_resolves_mentions_and_omits_content_and_embeds(pool: SqlitePool) {
    let s = Setup::new(pool).await;
    let heard = s.hear().await;
    let mut conn = s.pool.acquire().await.unwrap();
    let xiaoming = platform::principals(&mut conn, &[heard.sender.identity])
        .await
        .unwrap()[&heard.sender.identity];
    let components = vec![json!({
        "type": 17,
        "accent_color": 3_899_382,
        "components": [
            {
                "type": 10,
                "content": format!("给 [mention#{xiaoming}] 和 `[mention#{xiaoming}]` 的日报")
            },
            { "type": 14, "divider": true, "spacing": 1 }
        ]
    })];
    let draft = Draft {
        reply_to: Some(heard.id),
        nodes: vec![
            DraftNode::Text {
                text: "给 ".into()
            },
            DraftNode::Mention {
                principal: xiaoming,
            },
            DraftNode::Text {
                text: " 的日报".into(),
            },
        ],
    };
    let by = ingest::By::Program {
        via: Some(max_core::render::Via::SendComponents),
        quiet: true,
        unit: Some("digest.service".into()),
        level: None,
        title: None,
        components: Some(components),
    };
    let message = ingest::said(&mut conn, &s.place, draft, None, by, Utc::now(), offset())
        .await
        .unwrap()
        .unwrap();
    drop(conn);

    s.send_all(vec![Outgoing {
        place: Arc::clone(&s.place),
        message: Arc::new(message),
        receipt: None,
    }])
    .await;

    let created = s.created();
    assert_eq!(created.len(), 1);
    let sent = &created[0];
    assert_eq!(sent.flags, Some(IS_COMPONENTS_V2 | SUPPRESS_NOTIFICATIONS));
    assert_eq!(sent.allowed_mentions.parse, Vec::<&str>::new());
    assert_eq!(sent.allowed_mentions.users, vec!["2002"]);
    assert_eq!(
        sent.message_reference,
        Some(Reference {
            message_id: "5000".into(),
            fail_if_not_exists: false,
        })
    );
    // Discord rejects `content` on IS_COMPONENTS_V2 payloads.
    let wire: Value = serde_json::to_value(sent).unwrap();
    assert!(wire.get("content").is_none(), "{wire}");
    assert!(wire.get("embeds").is_none(), "{wire}");
    assert_eq!(
        wire["components"],
        json!([
            { "type": 10, "content": "-# from digest.service" },
            {
                "type": 17,
                "accent_color": 3_899_382,
                "components": [
                    {
                        "type": 10,
                        "content": format!("给 <@2002> 和 `[mention#{xiaoming}]` 的日报")
                    },
                    { "type": 14, "divider": true, "spacing": 1 }
                ]
            }
        ])
    );
}
