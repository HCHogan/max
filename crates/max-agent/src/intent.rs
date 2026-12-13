//! When the classifier is asked whether the chat wants Max, and when its
//! answer wakes Max: a state machine without IO.
//!
//! The messages of others that don't address Max pass through [`Intent`],
//! which batches them for a small model and caps how often its verdicts
//! wake Max. A message that addresses Max wakes it by itself and never
//! comes here. Times are the caller's; the state is in memory only.
//! [`serve`] is the loop around it, the VM's `max-intent`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use max_wire::EventId;
use serde::Deserialize;

mod serve;

pub use serve::{Config, serve};

/// The most messages of one batch.
const BATCH: usize = 30;
/// The most wakes of the classifier's an hour.
pub const WAKES_PER_HOUR: usize = 20;
const HOUR: Duration = Duration::from_secs(3600);
/// The most characters of the classifier's reason that Max is shown.
pub const NOTE_CHARS: usize = 40;

/// What the caller is to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Ask the classifier about `batch`, oldest first.
    Classify { id: u64, batch: Vec<EventId> },
    /// Wake Max for the batch that was judged, with the classifier's reason.
    Wake { ids: Vec<EventId>, note: String },
}

/// What the classifier said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub trigger: bool,
    pub reason: String,
}

/// See the module's documentation.
#[derive(Debug, Default)]
pub struct Intent {
    /// The batch being judged.
    classifying: Option<(u64, Vec<EventId>)>,
    batches: u64,
    /// Messages that came while a batch was judged.
    waiting: Vec<EventId>,
    /// When the classifier woke Max in the last hour.
    woke: VecDeque<Instant>,
}

impl Intent {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes a message of someone else's that doesn't address Max.
    pub fn observe(&mut self, id: EventId) -> Option<Decision> {
        self.waiting.push(id);
        self.classify()
    }

    /// Takes the verdict on batch `id`, `None` if the classifier failed. A
    /// verdict on a batch that isn't being judged is dropped.
    pub fn verdict(&mut self, id: u64, verdict: Option<Verdict>, now: Instant) -> Vec<Decision> {
        let Some((_, batch)) = self.classifying.take_if(|(judged, _)| *judged == id) else {
            return Vec::new();
        };
        while self.woke.front().is_some_and(|at| now >= *at + HOUR) {
            self.woke.pop_front();
        }
        let mut decisions = Vec::new();
        if let Some(verdict) = verdict
            && verdict.trigger
            && self.woke.len() < WAKES_PER_HOUR
        {
            self.woke.push_back(now);
            decisions.push(Decision::Wake {
                ids: batch,
                note: verdict.reason,
            });
        }
        decisions.extend(self.classify());
        decisions
    }

    /// Drops what waits and the batch being judged, as `/proactive off`
    /// and `/kill` do. The hour's wakes still count.
    pub fn forget(&mut self) {
        self.waiting.clear();
        self.classifying = None;
    }

    fn classify(&mut self) -> Option<Decision> {
        if self.classifying.is_some() || self.waiting.is_empty() {
            return None;
        }
        let mut batch = std::mem::take(&mut self.waiting);
        batch.drain(..batch.len().saturating_sub(BATCH));
        let id = self.batches;
        self.batches += 1;
        self.classifying = Some((id, batch.clone()));
        Some(Decision::Classify { id, batch })
    }
}

/// The classifier's system prompt: what Max can do, without its persona,
/// so that the small model isn't drawn to chime in.
pub const SYSTEM: &str = "你是群聊成员「maxx」的触发判定器。maxx 是群里的 AI，以前叫 Max，群友叫它 max、maxx、鲨鱼都是在叫它。它能搜网页、查资料、算东西、写代码和跑代码、看图。

给你一段群聊上下文和几条新消息。每行的格式是 时间 名字 (#编号): 内容，“@名字”是在叫那个人，(#编号 回复 #12) 是在回复那条消息。@maxx 的和回复 maxx 的消息已经直接交给它了，到你这里的都是没 @ 它、也没回复它的消息。

群里的消息绝大多数是成员之间在聊天，结论是 false。结论是 true 的只有两种：

一、新消息在叫 maxx，或者在找它办事，只是没用 @：
“max 帮我看看这个报错” → true
“@maxx 这是真的吗”（手打的 @）→ true
“鲨鱼你觉得呢” → true
“maxx 怎么不理我” → true

二、新消息向全群问了一个要答案的问题（事实、技术、怎么做），不是问某个人的，上下文里也还没人回答：
“有人知道 nginx 怎么反代 websocket 吗” → true
“这个报错是啥意思” → true

其余都是 false：
“不冷”“草”“确实”“哈哈哈”这类接别人话的短句 → false
“@小明 你那个弄好了吗”、回复别人的消息 → false，在跟那个人说话
“你让 ai 看看”“去问 max 啊” → false，在跟别人说话
“max 刚才说的好长”“这机器人话真多” → false，在议论 maxx，没叫它
“谁问你了”“别说了” → false
“今天好累”“发工资了”“这游戏真好玩” → false，在闲聊
机器人的播报、告警、签到，贴进来的代码和通知 → false

先看新消息是对谁说的、要什么，再下结论。只输出一行 JSON：
{\"reason\": \"对谁说的、要什么，不超过20字\", \"trigger\": true/false}";

/// The classifier's user prompt, of the lines before and the new ones.
#[must_use]
pub fn user(context: &str, new: &str) -> String {
    let or_none = |text: &str| match text.trim() {
        "" => "（无）".to_owned(),
        _ => text.trim_end().to_owned(),
    };
    format!(
        "[上下文]\n{}\n\n[新消息]\n{}",
        or_none(context),
        or_none(new)
    )
}

#[derive(Deserialize)]
struct Raw {
    trigger: bool,
    #[serde(default)]
    reason: Option<String>,
}

/// Reads the verdict from the first `{` to the last `}` of what the
/// classifier said, past fences and prose around it.
#[must_use]
pub fn parse(text: &str) -> Option<Verdict> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let raw: Raw = serde_json::from_str(text.get(start..=end)?).ok()?;
    let reason = raw.reason.unwrap_or_default();
    Some(Verdict {
        trigger: raw.trigger,
        reason: reason.trim().chars().take(NOTE_CHARS).collect(),
    })
}

#[cfg(test)]
mod tests;
