//! Tool call task spawned per call in `Step::RunTools` inside the core's `io`
//! scope; always delivers a single `Did::ToolDone` back to the actor.

use max_core::item::ToolOutput;
use max_core::tools::Call;
use tokio::sync::mpsc::UnboundedSender;

use super::report::Report;
use super::{Did, TaskId};
use crate::tools;
use crate::vm::Vms;

pub(super) async fn call(
    vms: Option<Vms>,
    context: tools::Context,
    call: Call,
    task: TaskId,
    mailbox: UnboundedSender<Did>,
) {
    let id = call.id.clone();
    let report = Report::new(mailbox, move || Did::ToolDone {
        task,
        call: id,
        out: ToolOutput::text("the tool call broke off without a result", true, 20),
    });
    let out = tools::run(call.tool, vms.as_ref(), &context).await;
    report.send(Did::ToolDone {
        task,
        call: call.id,
        out,
    });
}
