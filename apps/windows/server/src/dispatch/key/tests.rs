//! Tab 与分页的三端约定；直接注入整句补全状态，不接云服务。
use crate::dispatch::{Router, RouterConfig};
use lightbookinput_core::{CustomPhrase, Engine};
use lightbookinput_dictionary::{Dictionary, EnglishGlossary, WordList};
use lightbookinput_platform::protocol::{
    ClientMessage, Frame, KeyEvent, KeyModifiers, KeyOutcome, PROTOCOL_VERSION, ServerMessage,
    SessionId,
};

fn router(size: usize) -> Router {
    let mut engine = Engine::new(Dictionary::parse("你\tni\t100\n").unwrap()).with_english(
        WordList::parse("hello\thello\t100\nhelp\thelp\t90\nheld\theld\t80\n").unwrap(),
    );
    engine
        .set_custom_phrases(
            (1..=9)
                .map(|position| CustomPhrase {
                    code: "qq".into(),
                    text: format!("第{position}项"),
                    position,
                    enabled: true,
                })
                .collect(),
        )
        .unwrap();
    let mut router = Router::new(
        engine,
        RouterConfig {
            page_size: size,
            ..Default::default()
        },
    );
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    router
}
fn key(
    router: &mut Router,
    code: u32,
    character: Option<char>,
    modifiers: KeyModifiers,
) -> (KeyOutcome, Option<String>, Frame) {
    match router
        .handle(ClientMessage::Key {
            session: SessionId(1),
            event: KeyEvent::new(code, character, modifiers),
        })
        .unwrap()
    {
        ServerMessage::KeyResult {
            outcome,
            commit,
            frame,
            ..
        } => (outcome, commit, frame),
        _ => panic!("key result"),
    }
}
fn compose(router: &mut Router, text: &str, modifiers: KeyModifiers) {
    for c in text.chars() {
        key(router, c as u32, Some(c), modifiers);
    }
}
#[test]
fn tab_and_backtab_page_boundaries_and_current_page_selection() {
    for size in [1, 4, 5, 9] {
        let mut router = router(size);
        let normal = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..normal
        };
        assert_eq!(key(&mut router, 9, None, normal).0, KeyOutcome::Passthrough);
        assert_eq!(key(&mut router, 9, None, shift).0, KeyOutcome::Passthrough);
        compose(&mut router, "qq", normal);
        assert_eq!(key(&mut router, 9, None, shift).2.page, 0);
        let last = 9_usize.div_ceil(size) - 1;
        for page in 1..=last {
            let result = key(&mut router, 9, None, normal);
            assert_eq!(result.0, KeyOutcome::Consumed);
            assert_eq!((result.2.page, result.2.highlight), (page, 0));
        }
        let frame = key(&mut router, 9, None, normal).2;
        assert_eq!(frame.page, last);
        let expected = frame.candidates.items[0].text.clone();
        assert_eq!(
            key(&mut router, b'1' as u32, Some('1'), normal).1,
            Some(expected)
        );
        compose(&mut router, "qq", normal);
        key(&mut router, 0x22, None, normal);
        assert_eq!(key(&mut router, 9, None, shift).2.page, 0);
        assert_eq!(key(&mut router, 0x21, None, normal).2.page, 0);
    }
}
#[test]
fn shift_tab_precedes_prediction_and_english_commit() {
    let mut router = router(1);
    let normal = KeyModifiers::default();
    router.config.english_candidates = true;
    compose(&mut router, "qq", normal);
    router.sentence = Some("可控补全".into());
    let result = key(
        &mut router,
        9,
        None,
        KeyModifiers {
            shift: true,
            ..normal
        },
    );
    assert_eq!(result.1, None);
    assert_eq!(router.sentence.as_deref(), Some("可控补全"));
    assert_eq!(
        key(&mut router, 9, None, normal).1.as_deref(),
        Some("可控补全")
    );
    let english = KeyModifiers {
        english_mode: true,
        ..normal
    };
    compose(&mut router, "hel", english);
    key(&mut router, 0x22, None, english);
    let previous = key(
        &mut router,
        9,
        None,
        KeyModifiers {
            shift: true,
            ..english
        },
    );
    assert_eq!(previous.1, None);
    assert_eq!(previous.2.page, 0);
    let expected = previous.2.candidates.items[previous.2.highlight]
        .text
        .clone();
    assert_eq!(key(&mut router, 9, None, english).1, Some(expected));
}
#[test]
fn tab_with_raw_input_and_no_candidates_is_consumed_without_commit() {
    let mut router = router(5);
    compose(&mut router, "zzzz", KeyModifiers::default());
    let result = key(&mut router, 9, None, KeyModifiers::default());
    assert_eq!(result.0, KeyOutcome::Consumed);
    assert_eq!(result.1, None);
    assert_eq!(result.2.page, 0);
}

#[test]
fn programmer_arrow_keys_move_the_gloss_cursor_and_commit_the_selected_sense() {
    let normal = KeyModifiers::default();
    let mut engine = Engine::new(Dictionary::parse("你\tni\t100\n好\thao\t90\n").unwrap());
    engine.set_english_glossary(EnglishGlossary::parse("你好\thello; hi\n").unwrap());
    let mut router = Router::new(
        engine,
        RouterConfig {
            page_size: 9,
            ..Default::default()
        },
    );
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    compose(&mut router, "nihao", normal);
    let frame = key(&mut router, 0xC0, None, normal).2;
    let slot = frame
        .candidates
        .items
        .iter()
        .position(|candidate| candidate.text == "你好")
        .expect("「你好」应在当前页")
        + 1;
    // 左右与上下都驱动第二行释义光标：切到第二条，数字键上屏对应的那一条。
    let (outcome, commit, frame) = key(&mut router, 0x27, None, normal);
    assert_eq!((outcome, commit), (KeyOutcome::Consumed, None));
    assert_eq!(frame.gloss_selected, 1);
    let (outcome, commit, after) = key(
        &mut router,
        0x30 + slot as u32,
        char::from_digit(slot as u32, 10),
        normal,
    );
    assert_eq!(
        (outcome, commit.as_deref()),
        (KeyOutcome::Consumed, Some("hi"))
    );
    assert!(after.is_empty());
}

/// 每页 9 个时 `0` 不是候选键：程序员模式应当退出，并把 `0` 当普通字符上屏。
#[test]
fn programmer_zero_falls_through_when_page_size_is_nine() {
    let normal = KeyModifiers::default();
    let mut engine = Engine::new(Dictionary::parse("你\tni\t100\n好\thao\t90\n").unwrap());
    engine.set_english_glossary(EnglishGlossary::parse("你好\thello\n").unwrap());
    let mut router = Router::new(
        engine,
        RouterConfig {
            page_size: 9,
            ..Default::default()
        },
    );
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    compose(&mut router, "nihao", normal);
    key(&mut router, 0xC0, None, normal);
    let (outcome, commit, frame) = key(&mut router, 0x30, Some('0'), normal);
    assert_eq!((outcome, commit.as_deref()), (KeyOutcome::Consumed, None));
    let preedit: String = frame
        .preedit
        .iter()
        .map(|part| part.text.as_str())
        .collect();
    assert!(preedit.ends_with('0'), "{preedit}");
    assert!(!router.programmer);
}

/// 每页 10 个时 `0` 是第 10 格：程序员模式里上屏该候选的英文释义。
#[test]
fn programmer_zero_selects_the_tenth_gloss_when_page_size_is_ten() {
    let normal = KeyModifiers::default();
    let mut engine = Engine::new(
        Dictionary::parse(
            "一\tshi\t10000\n二\tshi\t9000\n三\tshi\t8000\n四\tshi\t7000\n五\tshi\t6000\n六\tshi\t5000\n七\tshi\t4000\n八\tshi\t3000\n九\tshi\t2000\n十\tshi\t1000\n",
        )
        .unwrap(),
    );
    engine.set_english_glossary(EnglishGlossary::parse("十\tten\n").unwrap());
    let mut router = Router::new(
        engine,
        RouterConfig {
            page_size: 10,
            ..Default::default()
        },
    );
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    compose(&mut router, "shi", normal);
    key(&mut router, 0xC0, None, normal);
    let (outcome, commit, after) = key(&mut router, 0x30, Some('0'), normal);
    assert_eq!(
        (outcome, commit.as_deref()),
        (KeyOutcome::Consumed, Some("ten"))
    );
    assert!(after.is_empty());
}
