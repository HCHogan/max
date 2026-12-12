use super::*;
use crate::testing::{at, info, message};

#[test]
fn the_tail_moves_by_strides() {
    let budgets = Budgets { high: 100, low: 50 };
    assert_eq!(tail_start(&[30, 30, 30], budgets), 0);
    // 120 is 20 over: one stride of 50 goes.
    assert_eq!(tail_start(&[30, 30, 30, 30], budgets), 2);
    // Still within the same stride: the start stays.
    assert_eq!(tail_start(&[30, 30, 30, 30, 10, 10], budgets), 2);
    assert_eq!(tail_start(&[200], budgets), 1);
}

fn text(item: &Item) -> String {
    match &item.item.kind {
        avouch::ItemKind::System { text } => text.clone(),
        avouch::ItemKind::User { parts } => parts
            .iter()
            .map(|part| match part {
                Part::Text { text } => text.as_str(),
                _ => "<image>",
            })
            .collect(),
        _ => String::new(),
    }
}

/// A turn's base begins with the blocks of the one before it: the next
/// turn's tail is cut where the last one's ended.
#[test]
fn turns_share_their_prefix() {
    let info = info(false);
    let render = Render::new(&info);
    let pictures = HashMap::new();
    let volatile = Volatile {
        now: at(12, 0),
        info: &info,
        memory: "- 小明喜欢猫 (#1)",
        pictures: &pictures,
    };
    let budgets = Budgets::for_window(200_000);
    let mut lines: Vec<Line> = (1..=5)
        .map(|id| Line::Event(message(id, at(11, u32::try_from(id).unwrap()), "聊天")))
        .collect();
    let first = base(
        "系统".into(),
        &render,
        &lines,
        Some((5, 0)),
        &[],
        budgets,
        &volatile,
    );
    assert_eq!(first.cut, (5, 0));
    let texts: Vec<String> = first.items.iter().map(|item| text(item)).collect();
    assert_eq!(texts.len(), 3);
    assert!(
        texts[2].ends_with("[新消息]\n19:05 小明 (#5): 聊天\n"),
        "{}",
        texts[2]
    );
    assert!(texts[2].contains("[记忆]\n- 小明喜欢猫"));
    assert!(texts[2].contains("<@1> maxx（你）\n<@12> 小明（管理员）"));

    lines.extend((6..=8).map(|id| Line::Event(message(id, at(11, 10), "又聊"))));
    let second = base(
        "系统".into(),
        &render,
        &lines,
        Some((8, 0)),
        &[first.cut],
        budgets,
        &volatile,
    );
    let again: Vec<String> = second.items.iter().map(|item| text(item)).collect();
    assert_eq!(again[..2], texts[..2]);
    assert_eq!(
        again[2],
        "19:05 小明 (#5): 聊天\n19:10 小明 (#6): 又聊\n19:10 小明 (#7): 又聊\n"
    );
    assert_eq!(second.cut, (8, 0));
}

#[test]
fn memory_within_its_budget() {
    assert_eq!(memory("短\n"), "短");
    let near = "字".repeat(2600);
    assert!(memory(&near).ends_with("token。）"));
    let over = format!("{}\n{}", "字".repeat(2000), "字".repeat(2000));
    let shown = memory(&over);
    assert!(shown.starts_with(&"字".repeat(2000)));
    assert!(shown.ends_with("从这里往后没加载。）"));
}
