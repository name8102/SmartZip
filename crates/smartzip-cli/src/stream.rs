//! Machine channels are disjoint: one JSON document, JSON Lines, or verified
//! bytes with optional JSON Lines on stderr. Service commands keep their framing.
use super::Command;
use serde::Serialize;
use serde_json::{json, Value};
use smartzip_core::{SmartZipError, TaskEvent, TaskEventKind};
use std::{
    io::{self, Write},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) struct Events {
    pub command: &'static str,
    pub binary: bool,
}
impl Events {
    pub fn for_command(c: &Command) -> Option<Self> {
        let (command, binary) = match c {
            Command::Cat(v) if v.events => ("cat", true),
            Command::Detect(v) if v.io.events => ("detect", false),
            Command::List(v) if v.io.events => ("list", false),
            Command::Test(v) if v.io.events => ("test", false),
            Command::Extract(v) if v.io.events => {
                if super::pipes::binary(c) {
                    ("cat", true)
                } else {
                    ("extract", false)
                }
            }
            _ => return super::write::events(c),
        };
        Some(Self { command, binary })
    }
    pub fn emit(&self, mut data: Value) -> io::Result<()> {
        data["schema_version"] = 1.into();
        data["command"] = self.command.into();
        let mut line = serde_json::to_vec(&data)?;
        line.push(b'\n');
        if self.binary {
            let mut stream = io::stderr().lock();
            stream.write_all(&line)?;
            stream.flush()
        } else {
            let mut stream = io::stdout().lock();
            stream.write_all(&line)?;
            stream.flush()
        }
    }
    pub fn failure(&self, error: &(dyn std::error::Error + 'static), code: i32) {
        let category = error
            .downcast_ref::<SmartZipError>()
            .map(SmartZipError::category)
            .or_else(|| {
                error
                    .downcast_ref::<io::Error>()
                    .map(smartzip_core::io_category)
            })
            .unwrap_or("request_failed");
        let _ = self.emit(json!({
            "event":"result", "exit_code":code, "status":status(code),
            "category":category, "error":error.to_string(),
            "result":{"status":status(code),"exit_code":code,"category":category,"payloads":payloads(error)},
        }));
    }
    fn task(&self, task: &TaskEvent) -> io::Result<()> {
        // No credential identifiers, worker diagnostics or free-form messages.
        let mut value = match &task.kind {
            TaskEventKind::Progress(p) => json!({"event":"progress","percent":p.percent}),
            TaskEventKind::OutputCreated { path } => json!({"event":"output","path":path}),
            TaskEventKind::Decision {
                stage,
                action,
                policy_key,
                ..
            } => json!({"event":"decision","stage":stage,"action":action,"key":policy_key}),
            TaskEventKind::ExtractPhase { phase, depth } => {
                json!({"event":"phase","phase":phase,"depth":depth})
            }
            TaskEventKind::TestPhase {
                path,
                phase,
                pass_id,
            } => json!({"event":"phase","path":path,"phase":phase,"pass_id":pass_id}),
            TaskEventKind::EmbeddedArchiveSelectionRequired {
                path,
                findings_count,
            } => {
                json!({"event":"decision","stage":"embedded","action":"selection_required","path":path,"count":findings_count})
            }
            TaskEventKind::LargeEmbeddedScanConfirmationRequired {
                path, file_size, ..
            } => {
                json!({"event":"decision","stage":"scan","action":"confirmation_required","path":path,"bytes":file_size})
            }
            TaskEventKind::EncodingDetected(v) => {
                json!({"event":"encoding","confidence":v.confidence,"selected":v.selected})
            }
            TaskEventKind::Started => json!({"event":"started"}),
            TaskEventKind::Warning { .. } => json!({"event":"warning"}),
            _ => return Ok(()),
        };
        value["task_id"] = json!(task.task_id);
        self.emit(value)
    }
}

pub(super) fn listener(
    command: &'static str,
    cancel: CancellationToken,
) -> smartzip_engine::TaskEventListener {
    let sink = Events {
        command,
        binary: false,
    };
    Arc::new(move |task| {
        if sink.task(task).is_err() {
            cancel.cancel();
        }
    })
}
pub(super) fn status(code: i32) -> &'static str {
    match code {
        0 => "completed",
        2 => "partial",
        3 => "pending_decision",
        130 => "cancelled",
        _ => "failed",
    }
}

pub(super) fn report(
    command: &'static str,
    result: &impl Serialize,
    exit_code: i32,
    events: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(result)?;
    let obj = value
        .as_object_mut()
        .ok_or("expected a structured command result")?;
    obj.entry("schema_version").or_insert(json!(1));
    obj.entry("command").or_insert(json!(command));
    obj.entry("status").or_insert(json!(status(exit_code)));
    obj.entry("exit_code").or_insert(json!(exit_code));
    if exit_code == 130 {
        obj.insert("category".into(), json!("cancelled"));
    }
    if events {
        obj.remove("events");
        Events{command,binary:false}.emit(json!({"event":"result","exit_code":exit_code,"status":status(exit_code),"category":value.get("category"),"result":value}))?;
    } else {
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &value)?;
        writeln!(out)?;
    }
    Ok(())
}
pub(super) fn binary_progress(command: &'static str, phase: &str) -> io::Result<()> {
    Events {
        command,
        binary: true,
    }
    .emit(json!({"event":"phase","phase":phase}))
}
pub(super) fn binary_result(command: &'static str, bytes: u64) -> io::Result<()> {
    Events {
        command,
        binary: true,
    }
    .emit(json!({"event":"result","status":"completed","exit_code":0,"bytes":bytes}))
}

pub(super) fn payloads<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> &'a [smartzip_core::PayloadRef] {
    match error.downcast_ref::<SmartZipError>() {
        Some(SmartZipError::PayloadRequired { payloads }) => payloads,
        _ => &[],
    }
}
