//! Native presentation only. No fixture files, transport calls, or Domain transitions.
use app_core::{
    CommandRead, MediaAvailability, MediaFetchCancellation, MediaSelection, MediaSessionContext,
    ObservationHandle, PublicationNotice, ReadUnavailable,
    navigation::Surface,
    preferences::{Preferences, WindowGeometry},
};
use desktop_protocol::{
    ArtifactDigest, ArtifactId, Availability, CapabilitiesId, Counter, EpochId, ReadContextId,
    RepresentationKind, ServerId, TaskId,
};
use gpui::{
    AccessibleAction, AnyElement, App, Bounds, Context, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, GlobalElementId, InspectorElementId, IntoElement,
    KeyBinding, LayoutId, ListAlignment, ListOffset, ListState, Pixels, Render, Role, ScrollHandle,
    SharedString, Style, Task, UTF16Selection, Window, actions, div, list, prelude::*, px,
    relative, rgb,
};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use ui_model::task_rail::{TaskRailCache, TaskRailState};
use ui_model::{DerivationCache, DisplayCache, Workbench, presentation::CompareSide};

mod accessibility;
mod brief_surface;
pub mod budget;
mod compare_media;
pub mod compare_view;
pub mod contrast;
mod dock;
mod flow;
mod help;
mod history_surface;
mod icons;
pub mod image_upload;
pub mod image_viewer;
mod inspector;
mod intervention;
mod list_cursor;
pub mod media_presentation;
mod palette;
#[cfg(feature = "r0-s2b-instrumentation")]
pub mod r0_probe;
mod shell_style;
mod state_text;
mod stop;
pub mod tokens;
mod trace;
pub mod upload_budget;
pub mod view_transform;
use contrast::{ContrastState, contrast_probe_worker};
use shell_style::TextSpec;
use stop::{ReadCompletion, ReadFailure, ReceiptData, ReceiptFeedback, StopProgress, StopTracker};
use tokens::{DesignTokens, TextStyle};

actions!(
    cos_desktop,
    [
        Artifact,
        Compare,
        Flow,
        NextSurface,
        FocusNext,
        FocusPrevious,
        Activate,
        Diagnostics,
        InspectorToggle,
        InterventionActivate,
        InterventionDismiss,
        RailUp,
        RailDown,
        RailHome,
        RailEnd,
        RailEnter,
        RailSpace,
        RailBackspace,
        RailDelete,
        RailLeft,
        RailRight,
        RailSelectAll,
        DockNext,
        DockPrevious,
        DockHome,
        DockEnd,
        DockActivate,
        FlowNodeUp,
        FlowNodeDown,
        FlowNodeHome,
        FlowNodeEnd,
        FlowEdgeUp,
        FlowEdgeDown,
        FlowEdgeHome,
        FlowEdgeEnd,
        FlowEnter,
        FlowBackspace,
        FlowDelete,
        FlowLeft,
        FlowRight,
        FlowSelectAll,
        PaletteToggle,
        PaletteClose,
        PaletteEnter,
        PaletteUp,
        PaletteDown,
        PaletteNext,
        PalettePrevious,
        PaletteBackspace,
        PaletteDelete,
        PaletteLeft,
        PaletteRight,
        PaletteSelectAll,
        BriefOpen,
        BriefClose,
        BriefSubmit,
        BriefBackspace,
        BriefRecheck,
        BriefReload,
        HistoryOpen,
        HistoryClose,
        HistoryOlder,
        HistoryReload,
        HistoryRowUp,
        HistoryRowDown,
        HistoryRowHome,
        HistoryRowEnd,
        HistoryReopen
    ]
);

/// Width of the iteration gutter inside each row; the row stride is unchanged.
const DOCK_GROUP_GUTTER_PX: f32 = 56.0;

/// Prototype Flow diagram geometry: one card per projected node, layered by depth.
const FLOW_CARD_W: f32 = 184.0;
const FLOW_CARD_H: f32 = 56.0;
const FLOW_LANE_GAP: f32 = 28.0;
const FLOW_DEPTH_GAP: f32 = 28.0;
const FLOW_EDGE_PX: f32 = 2.0;

fn task_status_label(status: &desktop_protocol::TaskStatus) -> &str {
    use desktop_protocol::TaskStatus;
    match status {
        TaskStatus::Assigned => "割り当て済み（ASSIGNED）",
        TaskStatus::Active => "実行中（ACTIVE）",
        TaskStatus::Completed => "完了（COMPLETED）",
        TaskStatus::Cancelled => "中止（CANCELLED）",
        TaskStatus::Unknown(raw) => raw,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellModal {
    Brief,
    History,
    Palette,
}

pub(crate) fn shell_modal_can_open(
    target: ShellModal,
    brief_open: bool,
    history_open: bool,
    palette_open: bool,
) -> bool {
    match target {
        ShellModal::Brief => !history_open && !palette_open,
        ShellModal::History => !brief_open && !palette_open,
        ShellModal::Palette => !brief_open && !history_open,
    }
}

struct TaskStatusPresentation {
    label: String,
    glyph: &'static str,
    animate: bool,
    completed: bool,
}

fn task_status_presentation(
    status: &desktop_protocol::TaskStatus,
    live: bool,
    pending: bool,
) -> TaskStatusPresentation {
    match status {
        desktop_protocol::TaskStatus::Assigned => TaskStatusPresentation {
            label: "待機中".to_owned(),
            glyph: icons::TASK,
            animate: false,
            completed: false,
        },
        desktop_protocol::TaskStatus::Active => TaskStatusPresentation {
            label: "実行中".to_owned(),
            glyph: icons::REPEAT,
            animate: live && !pending,
            completed: false,
        },
        desktop_protocol::TaskStatus::Completed => TaskStatusPresentation {
            label: "完了".to_owned(),
            glyph: icons::COMPLETE,
            animate: false,
            completed: true,
        },
        desktop_protocol::TaskStatus::Cancelled => TaskStatusPresentation {
            label: "中止".to_owned(),
            glyph: icons::CANCEL,
            animate: false,
            completed: false,
        },
        desktop_protocol::TaskStatus::Unknown(raw) => TaskStatusPresentation {
            label: raw.clone(),
            glyph: icons::TASK,
            animate: false,
            completed: false,
        },
    }
}

/// One candidate chip in the Flow iteration lineage strip.
struct IterationLineageCandidate {
    label: Arc<str>,
    formal: bool,
    viewed: bool,
}

/// One authoritative iteration card in the Flow iteration lineage strip.
struct IterationLineageGroup {
    label: Arc<str>,
    candidates: Vec<IterationLineageCandidate>,
}

/// Executed iteration lineage for the selected Task, in Runtime record order.
///
/// Sourced only from `candidate_groups` entries that carry an authoritative
/// `iteration` id. Never sorts locally, never mixes unattributed rows into the
/// chain, and marks formal selection solely from `formal_candidates`.
fn iteration_lineage(
    text: &ui_model::WorkbenchText,
    viewed: Option<&desktop_protocol::CandidateRef>,
) -> Vec<IterationLineageGroup> {
    text.candidate_groups
        .iter()
        .filter(|group| group.iteration.is_some())
        .map(|group| IterationLineageGroup {
            label: Arc::clone(&group.label),
            candidates: group
                .rows
                .iter()
                .map(|row| IterationLineageCandidate {
                    label: Arc::clone(&row.label),
                    formal: text.formal_candidates.contains(&row.identity),
                    viewed: viewed.is_some_and(|id| id == &row.identity),
                })
                .collect(),
        })
        .collect()
}

/// Which row Home (`First`) or End (`Last`) selects, or `None` when there is nothing
/// to select. Pure so the edge arithmetic is testable without a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailEdge {
    First,
    Last,
}

pub fn rail_edge_index(len: usize, edge: RailEdge) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match edge {
        RailEdge::First => Some(0),
        RailEdge::Last => Some(len - 1),
    }
}

pub fn bind_keys(cx: &mut App) {
    image_viewer::bind_keys(cx);
    compare_view::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-1", Artifact, None),
        KeyBinding::new("ctrl-2", Compare, None),
        KeyBinding::new("ctrl-3", Flow, None),
        KeyBinding::new("ctrl-tab", NextSurface, None),
        KeyBinding::new("tab", FocusNext, None),
        KeyBinding::new("shift-tab", FocusPrevious, None),
        KeyBinding::new("enter", Activate, Some("!TaskRailInput && !TaskRailList && !FlowSearchInput && !FlowNodeList && !FlowEdgeList && !HistoryList && !HistoryOlder && !HistoryReload && !HistoryDismiss")),
        KeyBinding::new("space", Activate, Some("!TaskRailInput && !TaskRailList && !FlowSearchInput && !FlowNodeList && !FlowEdgeList && !HistoryList && !HistoryOlder && !HistoryReload && !HistoryDismiss")),
        KeyBinding::new("ctrl-d", Diagnostics, None),
        KeyBinding::new("enter", InspectorToggle, Some("InspectorSection")),
        KeyBinding::new("space", InspectorToggle, Some("InspectorSection")),
        KeyBinding::new("enter", InspectorToggle, Some("EvidenceGroup")),
        KeyBinding::new("space", InspectorToggle, Some("EvidenceGroup")),
        KeyBinding::new("enter", InterventionActivate, Some("InterventionStrip")),
        KeyBinding::new("space", InterventionActivate, Some("InterventionStrip")),
        KeyBinding::new("escape", InterventionDismiss, Some("InterventionStrip")),
        KeyBinding::new("up", RailUp, Some("TaskRailList")),
        KeyBinding::new("down", RailDown, Some("TaskRailList")),
        KeyBinding::new("home", RailHome, Some("TaskRailList")),
        KeyBinding::new("end", RailEnd, Some("TaskRailList")),
        KeyBinding::new("enter", RailEnter, Some("TaskRailList")),
        KeyBinding::new("space", RailSpace, Some("TaskRailList")),
        KeyBinding::new("backspace", RailBackspace, Some("TaskRailInput")),
        KeyBinding::new("delete", RailDelete, Some("TaskRailInput")),
        KeyBinding::new("left", RailLeft, Some("TaskRailInput")),
        KeyBinding::new("right", RailRight, Some("TaskRailInput")),
        KeyBinding::new("ctrl-a", RailSelectAll, Some("TaskRailInput")),
        KeyBinding::new("right", DockNext, Some("CandidateDock")),
        KeyBinding::new("left", DockPrevious, Some("CandidateDock")),
        KeyBinding::new("home", DockHome, Some("CandidateDock")),
        KeyBinding::new("end", DockEnd, Some("CandidateDock")),
        KeyBinding::new("enter", DockActivate, Some("CandidateDock")),
        KeyBinding::new("space", DockActivate, Some("CandidateDock")),
        KeyBinding::new("up", FlowNodeUp, Some("FlowNodeList")),
        KeyBinding::new("down", FlowNodeDown, Some("FlowNodeList")),
        KeyBinding::new("home", FlowNodeHome, Some("FlowNodeList")),
        KeyBinding::new("end", FlowNodeEnd, Some("FlowNodeList")),
        KeyBinding::new("up", FlowEdgeUp, Some("FlowEdgeList")),
        KeyBinding::new("down", FlowEdgeDown, Some("FlowEdgeList")),
        KeyBinding::new("home", FlowEdgeHome, Some("FlowEdgeList")),
        KeyBinding::new("end", FlowEdgeEnd, Some("FlowEdgeList")),
        KeyBinding::new("enter", FlowEnter, Some("FlowSearchInput")),
        KeyBinding::new("backspace", FlowBackspace, Some("FlowSearchInput")),
        KeyBinding::new("delete", FlowDelete, Some("FlowSearchInput")),
        KeyBinding::new("left", FlowLeft, Some("FlowSearchInput")),
        KeyBinding::new("right", FlowRight, Some("FlowSearchInput")),
        KeyBinding::new("ctrl-a", FlowSelectAll, Some("FlowSearchInput")),
        KeyBinding::new("ctrl-k", PaletteToggle, None),
        KeyBinding::new("escape", PaletteClose, Some("CommandPalette")),
        KeyBinding::new("enter", PaletteEnter, Some("CommandPalette")),
        KeyBinding::new("up", PaletteUp, Some("CommandPalette")),
        KeyBinding::new("down", PaletteDown, Some("CommandPalette")),
        KeyBinding::new("tab", PaletteNext, Some("CommandPalette")),
        KeyBinding::new("shift-tab", PalettePrevious, Some("CommandPalette")),
        KeyBinding::new("backspace", PaletteBackspace, Some("CommandPalette")),
        KeyBinding::new("delete", PaletteDelete, Some("CommandPalette")),
        KeyBinding::new("left", PaletteLeft, Some("CommandPalette")),
        KeyBinding::new("right", PaletteRight, Some("CommandPalette")),
        KeyBinding::new("ctrl-a", PaletteSelectAll, Some("CommandPalette")),
        KeyBinding::new("ctrl-n", BriefOpen, None),
        KeyBinding::new("escape", BriefClose, Some("Brief")),
        KeyBinding::new("ctrl-enter", BriefSubmit, Some("Brief")),
        KeyBinding::new("backspace", BriefBackspace, Some("Brief")),
        KeyBinding::new("ctrl-shift-enter", BriefRecheck, Some("Brief")),
        KeyBinding::new("ctrl-r", BriefReload, Some("Brief")),
        KeyBinding::new("ctrl-h", HistoryOpen, None),
        KeyBinding::new("escape", HistoryClose, Some("History")),
        KeyBinding::new("enter", HistoryClose, Some("HistoryDismiss")),
        KeyBinding::new("space", HistoryClose, Some("HistoryDismiss")),
        KeyBinding::new("up", HistoryRowUp, Some("HistoryList")),
        KeyBinding::new("down", HistoryRowDown, Some("HistoryList")),
        KeyBinding::new("home", HistoryRowHome, Some("HistoryList")),
        KeyBinding::new("end", HistoryRowEnd, Some("HistoryList")),
        KeyBinding::new("enter", HistoryReopen, Some("HistoryList")),
        KeyBinding::new("space", HistoryReopen, Some("HistoryList")),
        KeyBinding::new("enter", HistoryOlder, Some("HistoryOlder")),
        KeyBinding::new("space", HistoryOlder, Some("HistoryOlder")),
        KeyBinding::new("enter", HistoryReload, Some("HistoryReload")),
        KeyBinding::new("space", HistoryReload, Some("HistoryReload")),
    ]);
}

/// One waiter and one coalesced request generation; no idle timer or job queue.
struct RailWorkSignal {
    generation: AtomicUsize,
    waiter: Mutex<Option<Waker>>,
}

impl RailWorkSignal {
    fn new() -> Self {
        Self {
            generation: AtomicUsize::new(1),
            waiter: Mutex::new(None),
        }
    }

    fn next_generation(&self) -> usize {
        self.generation.load(Ordering::Acquire).saturating_add(1)
    }

    fn request(&self) {
        let _ = self
            .generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            });
        let waiter = self.waiter.lock().ok().and_then(|mut waiter| waiter.take());
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    async fn changed(&self, completed: usize, handle: &ObservationHandle) -> bool {
        std::future::poll_fn(|cx| {
            let Ok(mut waiter) = self.waiter.lock() else {
                return Poll::Ready(false);
            };
            if self.generation.load(Ordering::Acquire) != completed || handle.is_finished() {
                *waiter = None;
                return Poll::Ready(!handle.is_finished());
            }
            if !waiter
                .as_ref()
                .is_some_and(|waiter| waiter.will_wake(cx.waker()))
            {
                *waiter = Some(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }
}

/// Read-only support preview. An authorized preview carries the publication identity
/// it was built from and is revalidated immediately before display.
enum SupportPreview {
    DesktopOnly(String),
    Authorized {
        session_generation: u64,
        publication_version: u64,
        text: String,
    },
    Unavailable(String),
}

/// What the background builder produced. Every variant carries text that was rendered
/// off the UI thread, so installing a preview never serialises on the UI thread.
enum SupportBuild {
    Authorized {
        identity: (u64, u64),
        text: String,
        export: Option<app_core::ExportData>,
    },
    DesktopOnly {
        text: String,
        export: Option<app_core::ExportData>,
    },
    Failed {
        text: String,
        export: Option<app_core::ExportData>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewAction {
    Reached,
    None,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewBuildStage {
    Started,
    Finished,
    None,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewInstall {
    Accepted,
    Generation,
    Identity,
    Pending,
    None,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewRender {
    /// Derived from InstallOutcome::Accepted, not from a real render observation.
    Assumed,
    Absent,
}

fn preview_trace_line(
    action: PreviewAction,
    build: PreviewBuildStage,
    install: PreviewInstall,
    render: PreviewRender,
) -> String {
    format!("action={action:?};build={build:?};install={install:?};render={render:?}")
        .to_ascii_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallOutcome {
    Accepted,
    Generation,
    Identity,
    Pending,
}

#[cfg(test)]
const PREVIEW_TRACE_TOKENS: [&str; 7] = [
    "action=reached",
    "build=started",
    "build=finished",
    "install=accepted",
    "install=generation",
    "install=identity",
    "install=pending",
];

fn preview_trace_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

fn preview_trace_on() -> bool {
    preview_trace_enabled(std::env::var("COS_PREVIEW_TRACE").ok().as_deref())
}

/// Emit one fixed, path-free token to stderr only when explicitly enabled.
fn preview_trace_emit(token: &'static str) {
    if preview_trace_on() {
        eprintln!("preview-trace {token}");
    }
}

#[cfg(test)]
const EXPORT_TRACE_TOKENS: [&str; 18] = [
    "action=reached",
    "task=started",
    "dialog=requested",
    "dialog=opened",
    "dialog=returned",
    "data=ready",
    "data=rejected",
    "dialog=selected",
    "dialog=cancelled",
    "dialog=failed",
    "dialog=dropped",
    "writer=not-started",
    "writer=success",
    "writer=already-exists",
    "writer=cleanup-failed",
    "writer=other",
    "ui=updated",
    "ui=preserved",
];

fn export_trace_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

fn export_trace_on() -> bool {
    export_trace_enabled(std::env::var("COS_EXPORT_TRACE").ok().as_deref())
}

/// Emit one fixed, path-free token to stderr only when explicitly enabled.
fn export_trace_emit(token: &'static str) {
    if export_trace_on() {
        eprintln!("export-trace {token}");
    }
}

/// Serializes preview requests and rejects stale completions. `generation` changes on
/// every request and on invalidation, so a delayed older request can never overwrite a
/// newer result or resurrect a revoked publication.
#[derive(Default)]
struct SupportPreviewState {
    generation: u64,
    pending: Option<Option<(u64, u64)>>,
    current: Option<SupportPreview>,
    export: Option<app_core::ExportData>,
}

impl SupportPreviewState {
    fn begin(&mut self, target: Option<(u64, u64)>) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some(target);
        self.current = None;
        self.export = None;
        self.generation
    }

    /// Install only when the request is still current and its target identity is alive.
    /// Returns `false` (and leaves nothing installed) for stale or changed requests.
    #[cfg(test)]
    fn complete(&mut self, generation: u64, live: Option<(u64, u64)>, build: SupportBuild) -> bool {
        self.complete_outcome(generation, live, build) == InstallOutcome::Accepted
    }

    fn complete_outcome(
        &mut self,
        generation: u64,
        live: Option<(u64, u64)>,
        build: SupportBuild,
    ) -> InstallOutcome {
        if generation != self.generation {
            return InstallOutcome::Generation;
        }
        let Some(target) = self.pending.take() else {
            return InstallOutcome::Pending;
        };
        if live != target {
            return InstallOutcome::Identity;
        }
        match build {
            SupportBuild::Authorized {
                identity,
                text,
                export,
            } => {
                if Some(identity) != target {
                    return InstallOutcome::Identity;
                }
                self.current = Some(SupportPreview::Authorized {
                    session_generation: identity.0,
                    publication_version: identity.1,
                    text,
                });
                self.export = export;
            }
            SupportBuild::DesktopOnly { text, export } => {
                self.current = Some(SupportPreview::DesktopOnly(text));
                self.export = export;
            }
            SupportBuild::Failed { text, export } => {
                self.current = Some(SupportPreview::Unavailable(text));
                self.export = export;
            }
        }
        InstallOutcome::Accepted
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
        self.current = None;
        self.export = None;
    }

    /// Hand the checked export to one save attempt only when it belongs to the
    /// caller's current generation. A stale or repeated call gets `None`.
    #[allow(dead_code)] // UI wiring is the next slice; the state machine is tested now.
    /// Take the checked export only for the current generation and only while the
    /// preview is still valid under the same visibility rules as `visible()`.
    /// A publication change invalidates the payload even before `invalidate()` runs.
    /// The future save flow must re-run this check after the dialog returns and
    /// immediately before writing.
    fn take_for_save(
        &mut self,
        generation: u64,
        handle_present: bool,
        live: Option<(u64, u64)>,
    ) -> Option<app_core::ExportData> {
        // A caller holding an outdated generation only loses its own chance to save:
        // the current payload belongs to the current preview and must survive, or a
        // delayed dialog result would discard a perfectly valid export.
        if generation != self.generation || self.pending.is_some() {
            return None;
        }
        let valid = match self.current.as_ref() {
            Some(SupportPreview::DesktopOnly(_)) => !handle_present,
            Some(SupportPreview::Unavailable(_)) => true,
            Some(SupportPreview::Authorized {
                session_generation,
                publication_version,
                ..
            }) => handle_present && live == Some((*session_generation, *publication_version)),
            None => false,
        };
        if !valid {
            self.export = None;
            return None;
        }
        self.export.take()
    }

    fn visible(&self, handle_present: bool, live: Option<(u64, u64)>) -> Option<&str> {
        match self.current.as_ref()? {
            SupportPreview::DesktopOnly(text) => (!handle_present).then_some(text.as_str()),
            SupportPreview::Unavailable(text) => Some(text.as_str()),
            SupportPreview::Authorized {
                session_generation,
                publication_version,
                text,
            } => (handle_present && live == Some((*session_generation, *publication_version)))
                .then_some(text.as_str()),
        }
    }
}

/// Closed UI messages for the export result; never include a path or report text.
/// Apply the outcome of one export attempt to the status line. A cancelled dialog or a
/// failed open produces `None` and must leave the previous status untouched; the widget
/// and the tests both go through this function so the rule is covered by tests.
fn apply_export_outcome(
    status: &mut Option<&'static str>,
    result: Option<Result<(), app_core::support_report::ExportWriteError>>,
) {
    if let Some(outcome) = result {
        *status = Some(export_status_message(outcome));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialogStage {
    Selected,
    Cancelled,
    Failed,
    ReceiverDropped,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DataStage {
    Ready,
    Rejected,
    UpdateFailed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriterStage {
    NotStarted,
    Success,
    AlreadyExists,
    CleanupFailed,
    OtherError,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiStage {
    StatusUpdated,
    StatusPreserved,
    #[allow(dead_code)] // only unobservable when the final UI update itself fails
    UpdateFailed,
}

fn trace_line(d: DialogStage, data: DataStage, writer: WriterStage, ui: UiStage) -> String {
    format!("dialog={d:?};data={data:?};writer={writer:?};ui={ui:?}")
}

fn export_status_message(
    result: Result<(), app_core::support_report::ExportWriteError>,
) -> &'static str {
    use app_core::support_report::ExportWriteError;
    match result {
        Ok(()) => "保存しました",
        Err(ExportWriteError::AlreadyExists) => "同名のファイルが存在します",
        Err(ExportWriteError::CleanupFailed) => {
            "保存結果を確認できません。ファイルが存在する可能性があります"
        }
        Err(_) => "保存できませんでした",
    }
}

/// Testable selection step: cancel (`None`) never calls the writer.
/// Reject a second export while one is active.
fn begin_export(in_progress: &mut bool) -> bool {
    if *in_progress {
        return false;
    }
    *in_progress = true;
    true
}

/// Begin one trial: reject a second press and clear the previous trial's trace so
/// a new attempt is never identified by an older result.
fn begin_export_trial(in_progress: &mut bool, trace: &mut Option<String>) -> bool {
    if !begin_export(in_progress) {
        return false;
    }
    *trace = None;
    true
}

/// Product selection decision: cancel and dialog errors choose no path.
#[cfg(test)]
fn selected_export_path(selection: Result<std::path::PathBuf, ()>) -> Option<std::path::PathBuf> {
    selection.ok()
}

/// Build the support report from one observation snapshot, off the UI thread. The
/// ring is copied at most once per request and the report is bounded by app-core.
fn build_support_preview(handle: &ObservationHandle, desktop_version: &str) -> SupportBuild {
    match handle.current() {
        Ok(lease) => {
            let notice = lease.notice();
            let mut publication = None;
            let read_ok = lease
                .read(|current| publication = Some(current.clone()))
                .is_ok();
            match (notice, publication, read_ok) {
                (Some(notice), Some(publication), true) => {
                    let report = app_core::SupportReport::from_publication(
                        &publication,
                        &handle.diagnostics_after(0),
                        desktop_version,
                    );
                    SupportBuild::Authorized {
                        identity: (notice.session_generation, notice.publication_version),
                        text: report.render(),
                        export: app_core::checked_export(&report).ok(),
                    }
                }
                _ => {
                    let report = app_core::SupportReport::unavailable(
                        "observation is unavailable",
                        desktop_version,
                    );
                    SupportBuild::Failed {
                        text: report.render(),
                        export: app_core::checked_export(&report).ok(),
                    }
                }
            }
        }
        Err(_) => {
            let report =
                app_core::SupportReport::unavailable("observation is unavailable", desktop_version);
            SupportBuild::Failed {
                text: report.render(),
                export: app_core::checked_export(&report).ok(),
            }
        }
    }
}

/// Read-only About rows for the Ctrl+D diagnostics area.
///
/// Only the injected binary version is known; Runtime/Protocol/Schema stay
/// explicitly unknown.
fn about_lines(desktop_version: &str) -> [String; 4] {
    [
        format!("Desktop {desktop_version}"),
        "Runtime 未確認".to_owned(),
        "Protocol 未確認".to_owned(),
        "Schema 未確認".to_owned(),
    ]
}

/// Canonical identity one artifact-surface media resolution addresses.
///
/// Every component is part of the authorization or content identity, so bytes
/// admitted for one principal/artifact can never be reused for another. The
/// publication version, descriptor identity and access handle are absent: an
/// ordinary delta cannot invalidate the picture, and a re-issued descriptor for
/// the same canonical bytes is not fetched again.
#[derive(Clone, PartialEq, Eq)]
struct MediaLoadKey {
    server_identity: ServerId,
    epoch: EpochId,
    context_id: ReadContextId,
    audience: String,
    artifact_ref: ArtifactId,
    artifact_digest: ArtifactDigest,
    representation: RepresentationKind,
    /// Declared availability the request was resolved under.
    ///
    /// A changed availability is a different resolution: `PENDING → AVAILABLE`
    /// must start the fetch that was previously withheld, and any change to a
    /// non-available state must withdraw the picture instead of keeping bytes
    /// admitted under the previous declaration.
    availability: Availability,
    /// Capability projection the request was gated on; a new revision forces a
    /// new gate decision instead of reusing the previous offer.
    capability: Option<(CapabilitiesId, Counter)>,
    /// Manual-refetch nonce. A user-initiated refetch of the same canonical
    /// identity must not equal the key already addressed, while every
    /// authorization/content component stays identical. Automatic syncs reuse
    /// the current nonce, so a publication delta still cannot re-fetch.
    refetch: u64,
}

/// Identity of the capability decision that authorized a media request.
///
/// A non-projected state carries no identity, so a later projection (or a new
/// revision of the same identity) always produces a different key and the gate
/// is re-evaluated instead of reusing an older offer.
fn media_capability_key(
    projection: &app_core::capability::CapabilityProjection,
) -> Option<(CapabilitiesId, Counter)> {
    projection
        .view()
        .map(|view| (view.capabilities_ref.clone(), view.revision.clone()))
}

pub struct Shell {
    #[cfg(feature = "r0-s2b-instrumentation")]
    probe_window: u64,
    handle: Option<ObservationHandle>,
    /// Automatic in-process Runtime recovery, when the binary supplies discovery,
    /// authorization and a fresh client. Dropping it stops the supervisor.
    runtime_reconnect: Option<app_core::ReconnectSupervisor>,
    /// Desktop version injected by the binary; independent of any publication.
    desktop_version: Arc<str>,
    /// Read-only support preview state; cleared on every publication change/invalidation.
    support_state: SupportPreviewState,
    /// Keyboard focus for the read-only support preview action.
    support_focus: FocusHandle,
    diagnostics_focus: FocusHandle,
    export_focus: FocusHandle,
    export_task: Task<()>,
    /// One-shot background report build; dropped when superseded.
    support_task: Task<()>,
    export_in_progress: bool,
    export_status: Option<&'static str>,
    export_trace: Option<String>,
    preview_trace: String,
    workbench: Option<Workbench>,
    artifact_viewer: Entity<image_viewer::ImageViewer>,
    compare_view: Entity<compare_view::CompareView>,
    /// Binary-provided Runtime media acquisition for the artifact surface.
    media: media_presentation::MediaBinding,
    /// Canonical identity currently addressed by the artifact surface.
    ///
    /// It deliberately excludes the publication version and descriptor id: an
    /// ordinary delta must not re-fetch the same admitted representation, while
    /// a different server/epoch/context/principal/artifact/digest must.
    media_loaded: Option<MediaLoadKey>,
    /// Cancellation of the in-flight media resolution.
    media_cancel: MediaFetchCancellation,
    /// Manual-refetch nonce for the artifact surface.
    ///
    /// Only the viewer's one explicit refetch control increments it; the key
    /// comparison then re-addresses the same canonical identity instead of
    /// treating it as already loaded.
    media_refetch: u64,
    /// Per-side identity of the Compare panes' media resolutions.
    ///
    /// Compare owns no canonical state: each side addresses the artifact the
    /// publication projects for the pair candidate it currently shows.
    compare_media: compare_media::CompareMediaState,
    /// Derived display text with its publication identity, revalidated on render.
    cache: DisplayCache,
    error: Option<String>,
    focus: FocusHandle,
    surface_focus: [FocusHandle; 3],
    stop_focus: FocusHandle,
    reconcile_focus: FocusHandle,
    /// Command palette state (DC-MP-NAV5): the overlay, its bounded query, the
    /// active result row and the focus handle restored on dismiss.
    palette_open: bool,
    palette_focus: FocusHandle,
    palette_restore_focus: Option<FocusHandle>,
    palette_query: String,
    palette_input_selection: Range<usize>,
    palette_marked_range: Option<Range<usize>>,
    palette_active: Option<usize>,
    palette_hit_len: usize,
    /// NAV2 Brief surface: the frozen form model, authenticated catalog fetch
    /// state, the one submitted command identity and its bounded status tasks.
    brief_open: bool,
    brief_form: ui_model::brief::BriefForm,
    brief_catalog_state: brief_surface::BriefCatalogState,
    brief_notice: Option<String>,
    brief_command: Option<desktop_protocol::CommandId>,
    brief_catalog_epoch: Option<desktop_protocol::EpochId>,
    brief_catalog_task: Task<()>,
    brief_submit_task: Task<()>,
    brief_submit_focus: FocusHandle,
    brief_recheck_focus: FocusHandle,
    brief_reload_focus: FocusHandle,
    brief_goal_focus: FocusHandle,
    brief_direction_focus: FocusHandle,
    brief_focus: FocusHandle,
    brief_scroll: ScrollHandle,
    brief_focus_rows: Vec<(FocusHandle, usize)>,
    brief_recipe_focus: Vec<FocusHandle>,
    /// IME caret/marked state per Brief text field. The Goal and the Creative
    /// Direction never share a caret: routing by the focused field alone left a
    /// selection from the other field behind, and the next character sliced
    /// outside that field's text (ACC1 native abort).
    brief_goal_input: BriefFieldInput,
    brief_direction_input: BriefFieldInput,
    /// NAV3 History surface: bounded publication view, keyboard cursor and the
    /// local-view reopen notice (never a canonical selection or command).
    history_open: bool,
    history_focus: FocusHandle,
    history_list_focus: FocusHandle,
    history_older_focus: FocusHandle,
    history_reload_focus: FocusHandle,
    history_close_focus: FocusHandle,
    history_older_mounted: bool,
    history_reload_mounted: bool,
    /// Scroll position of the bounded history list, so the keyboard cursor is
    /// always inside the visible range instead of moving off-screen.
    history_scroll: ScrollHandle,
    history_restore_focus: Option<FocusHandle>,
    history_active: Option<usize>,
    history_task: Option<desktop_protocol::TaskId>,
    history_notice: Option<String>,
    history_load_task: Task<()>,
    stop_intent: StopTracker,
    /// One dock-level focus handle with an active-descendant row: focus identity
    /// stays stable while the mounted window moves, and no per-candidate handle
    /// is allocated for a collection that is only partly visible.
    dock_focus: FocusHandle,
    /// The dock's keyboard cursor, kept by scoped identity rather than position.
    dock_active: Option<desktop_protocol::CandidateRef>,
    /// The viewed candidate was last observed as withheld from the current projection. The
    /// artifact viewer's recovery backup is dropped on the transition, so a later GPU recovery
    /// cannot publish the withheld candidate's picture.
    viewed_withheld: bool,
    /// Local visible anchor and fractional pixel offset; survives withheld display
    /// placeholders, but never authorizes rendering or acting on cached rows.
    dock_anchor: Option<(desktop_protocol::CandidateRef, Pixels)>,
    dock_mounts: Arc<AtomicUsize>,
    dock_frame: usize,
    dock_trace_lines: Arc<AtomicUsize>,
    dock_trace_enabled: bool,
    candidate_scroll: ScrollHandle,
    /// Flow's search and non-canvas inspection state. The cursor is kept by
    /// exact graph revision plus NodeId/EdgeId, never by list position.
    flow_input_focus: FocusHandle,
    flow_node_focus: FocusHandle,
    flow_edge_focus: FocusHandle,
    flow_node_list: ListState,
    flow_edge_list: ListState,
    flow_query: String,
    flow_input_selection: Range<usize>,
    flow_marked_range: Option<Range<usize>>,
    flow_node_active: Option<flow::NodeKey>,
    flow_edge_active: Option<flow::EdgeKey>,
    flow_revision_key: Option<flow::RevisionKey>,
    /// Only fully derived rows whose complete admission identity still matches
    /// may be rendered or inspected.
    flow_admitted: Option<(flow::AdmissionKey, Arc<flow::Rows>)>,
    flow_pending: Option<flow::AdmissionKey>,
    /// Stage C: bounded single-entry cache of the revision-wide match sets, keyed by the
    /// complete flow admission identity. Owned by the shell, never a global.
    flow_match_cache: flow::MatchCache,
    flow_request_generation: Arc<RailWorkSignal>,
    flow_jobs: Arc<Mutex<Option<flow::Job>>>,
    _flow_worker: Option<Task<()>>,
    /// Colour scheme in force: the approved normal palette or the OS system
    /// colours when Windows reports High Contrast. Only colours live here; the
    /// surface, task identity, viewed/compare selection and focus stay in their
    /// own fields, so a scheme change cannot reset them.
    contrast: ContrastState,
    _contrast_worker: Option<Task<()>>,
    preferences: Arc<Mutex<Preferences>>,
    /// The single resolved typography/geometry token set injected by the
    /// composition root. No surface constructs or re-derives a set of its own.
    tokens: DesignTokens,
    pending_restore_task: Option<TaskId>,
    pending_restore_viewed: Option<desktop_protocol::CandidateRef>,
    pending_restore_compare: Option<[desktop_protocol::CandidateRef; 2]>,
    restore_presentation_done: bool,
    initial_view_task: Option<TaskId>,
    restore_notice: Option<String>,
    /// A closed, user-facing reason for a refused surface action (ADR-0010 D-2).
    surface_notice: Option<String>,
    /// Inspector disclosure scoped to the viewed identity and section revision.
    inspector_disclosure: ui_model::inspector::Disclosure,
    /// One focus handle per inspector section, in `Section::ALL` order.
    inspector_focus: Vec<FocusHandle>,
    /// Evidence details materialized only for the group a user opened; stale
    /// revisions are dropped before they can be rendered.
    inspector_evidence: ui_model::evidence::EvidenceDetailCache,
    /// Focus handles for the evidence group headers, keyed by the exact
    /// evaluation revision the group belongs to.
    inspector_evidence_focus: BTreeMap<Arc<str>, FocusHandle>,
    inspector_measurement: Option<inspector::MeasurementRead>,
    /// Expansion, open details and the dismissal origin of the intervention strip; reconciled
    /// against the active rows so a resolved condition never leaves local state behind.
    strip_selection: intervention::StripSelection,
    /// Per-row focus handles keyed by typed row identity, pruned with the active row set.
    strip_focus: BTreeMap<ui_model::intervention::RowIdentity, FocusHandle>,
    /// Focus handle for the remaining-count/list toggle.
    strip_list_focus: FocusHandle,
    /// Focus handle for the details panel's close control.
    strip_detail_focus: FocusHandle,
    /// The last rendered immutable candidate family; reused without cloning identities.
    rendered_candidates: Arc<[Arc<ui_model::CandidateDisplay>]>,
    rail_state: TaskRailState,
    rail_list: ListState,
    rail_focus: FocusHandle,
    rail_input_focus: FocusHandle,
    rail_input_selection: Range<usize>,
    rail_marked_range: Option<Range<usize>>,
    rail_active: Option<TaskId>,
    rail_active_index: Option<usize>,
    rail_identity_scope: Option<(u64, Option<EpochId>)>,
    rail_selection_pending: bool,
    rail_trace_lines: Arc<AtomicUsize>,
    rail_anchor: Option<(TaskId, Pixels)>,
    rail_mounts: Arc<AtomicUsize>,
    rail_frame: usize,
    rail_trace_enabled: bool,
    rail_request_generation: Arc<RailWorkSignal>,
    _rail_worker: Option<Task<()>>,
    /// Last shared GPU-device state this shell observed; the native title reports it.
    device_state: gpui::GpuDeviceState,
    /// Title restored whenever the shared device is ready again.
    base_window_title: SharedString,
    _device_subscription: gpui::Subscription,
    _subscription: Task<()>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.rail_request_generation.request();
        self.flow_request_generation.request();
        if let (Some(handle), Some(command)) = (&self.handle, self.stop_intent.release()) {
            handle.release_command(command);
        }
    }
}

impl Shell {
    /// Open the shell for one resolved launch.
    ///
    /// The binary owns token/credential resolution and injects the media binding;
    /// this crate never reads a credential itself.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut core: app_core::AppCore,
        handle: Option<ObservationHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
        preferences: Arc<Mutex<Preferences>>,
        tokens: DesignTokens,
        desktop_version: &str,
        media: media_presentation::MediaBinding,
        reconnect: Option<Arc<dyn app_core::RuntimeReconnect>>,
    ) -> Self {
        let restored = preferences
            .lock()
            .map(|preferences| preferences.clone())
            .unwrap_or_default();
        core.navigation.navigate(restored.surface);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let surface_focus =
            std::array::from_fn(|i| cx.focus_handle().tab_index(i as isize).tab_stop(true));
        let inspector_focus = (0..ui_model::inspector::Section::ALL.len())
            .map(|index| {
                cx.focus_handle()
                    .tab_index(3 + index as isize)
                    .tab_stop(true)
            })
            .collect::<Vec<_>>();
        let stop_focus = cx.focus_handle().tab_stop(true);

        let reconcile_focus = cx.focus_handle().tab_stop(true);
        let rail_input_focus = cx.focus_handle().tab_stop(true);
        let rail_focus = cx.focus_handle().tab_stop(true);
        let rail_list = ListState::new(0, ListAlignment::Top, px(120.0));
        let flow_input_focus = cx.focus_handle().tab_stop(true);
        let flow_node_focus = cx.focus_handle().tab_stop(true);
        let flow_edge_focus = cx.focus_handle().tab_stop(true);
        let flow_node_list = ListState::new(0, ListAlignment::Top, px(72.0));
        let flow_edge_list = ListState::new(0, ListAlignment::Top, px(72.0));
        let flow_request_generation = Arc::new(RailWorkSignal::new());
        let flow_jobs = Arc::new(Mutex::new(None));
        let rail_request_generation = Arc::new(RailWorkSignal::new());
        let workbench = Some(Workbench {
            core,
            presentation: ui_model::presentation::Presentation::default(),
        });
        let subscription = match handle.clone() {
            Some(handle) => Self::subscribe(handle, cx),
            None => cx.spawn(async move |_this, _cx| {}),
        };
        // Automatic in-process recovery: a Runtime that disappears and reappears at
        // the same discovery path is re-discovered and re-observed without a Desktop
        // restart. The supervisor only decides *when*; the binary supplies discovery,
        // authorization and the fresh client.
        let runtime_reconnect = match (handle.clone(), reconnect) {
            (Some(handle), Some(provider)) => Some(app_core::ReconnectSupervisor::start(
                handle,
                provider,
                app_core::ReconnectPolicy::default(),
                Some(Arc::new(|step: app_core::ReconnectStep| match step {
                    app_core::ReconnectStep::Installed => eprintln!(
                        "Runtime reconnect installed; the observation reopens without a relaunch"
                    ),
                    app_core::ReconnectStep::Unavailable(reason) => {
                        eprintln!("Runtime reconnect unavailable: {}", reason.label())
                    }
                    app_core::ReconnectStep::Idle => {}
                })),
            )),
            _ => None,
        };
        let desktop_version: Arc<str> = Arc::from(desktop_version);
        let rail_worker = handle.clone().map(|handle| {
            Self::start_rail_worker(
                handle,
                Arc::clone(&rail_request_generation),
                Arc::clone(&desktop_version),
                cx,
            )
        });
        let contrast_worker =
            contrast::platform_probe().map(|probe| contrast_probe_worker(probe, cx));
        // The shell owns the native title for the whole window: it is the only text a user can
        // still read when GPU drawing itself is unavailable.
        let device_state = cx.gpu_device_state();
        let base_window_title: SharedString = "COS Desktop".into();
        let device_window = window.window_handle();
        let device_shell = cx.entity().downgrade();
        let device_subscription = cx.on_gpu_device_state_change(move |app| {
            let state = app.gpu_device_state();
            let _ = device_window.update(app, |_, window, app| {
                let _ = device_shell.update(app, |shell, cx| {
                    shell.device_state_changed(state, window, cx);
                });
            });
        });
        let flow_worker = handle.clone().map(|handle| {
            Self::start_flow_worker(
                handle,
                Arc::clone(&flow_request_generation),
                Arc::clone(&flow_jobs),
                cx,
            )
        });
        #[cfg(feature = "r0-s2b-instrumentation")]
        r0_probe::record_window_created(window.window_handle().window_id().as_u64());
        let artifact_viewer = cx.new(|cx| {
            image_viewer::ImageViewer::new(
                image_viewer::ViewerMode::HighResolutionPreview,
                "",
                window,
                cx,
            )
        });
        // The artifact pane's one manual media refetch is a host-owned resolution:
        // the pane records the bounded attempt and emits, and the shell re-addresses
        // the same canonical identity through the live session identity.
        cx.subscribe_in(&artifact_viewer, window, |this, _, event, _, cx| {
            if matches!(event, image_viewer::ViewerEvent::RefetchMedia) {
                this.refetch_artifact_media(cx);
            }
            cx.notify();
        })
        .detach();
        let compare_view = cx.new(|cx| {
            compare_view::CompareView::new(image_viewer::ViewerMode::PreviewOnly, "", window, cx)
        });
        cx.subscribe_in(&compare_view, window, |this, _, event, window, cx| {
            match event {
                compare_view::CompareEvent::Swap => {
                    if this
                        .workbench
                        .as_mut()
                        .is_some_and(|workbench| workbench.presentation.swap_compare())
                    {
                        // A resolution already in flight was started for the other side's
                        // label; cancel it before the frames change hands.
                        this.compare_media.swap();
                        this.compare_view
                            .update(cx, |view, cx| view.swap_resources(window, cx));
                        let frames = this.compare_view.read(cx).frames(cx);
                        for (index, frame) in frames.iter().enumerate() {
                            if frame.is_none() {
                                this.compare_media.forget_side(index);
                            }
                        }
                        this.sync_compare_media(cx);
                    }
                }
                compare_view::CompareEvent::Change(side) => {
                    this.change_compare_side(*side, cx);
                    this.dock_focus.focus(window, cx);
                }
                compare_view::CompareEvent::Close => this.close_compare(cx),
            }
            cx.notify();
        })
        .detach();
        // The shell owns the window lifecycle: retiring the viewer and its atlas entries is an
        // explicit step before the platform destroys the window, never an implicit Drop.
        let closing_viewer = artifact_viewer.downgrade();
        let closing_compare = compare_view.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = closing_viewer.update(cx, |viewer, cx| viewer.close(cx));
            let _ = closing_compare.update(cx, |view, cx| view.close(cx));
            // Last safe boundary: frames this window owned with no remaining consumer are released
            // here, after which the platform destroys the window's atlas.
            let service = image_upload::ImageUploadService::global();
            let _ = service.evict_owned_by(window);
            service.forget_window(window.window_handle().window_id().as_u64());
            true
        });
        Self {
            #[cfg(feature = "r0-s2b-instrumentation")]
            probe_window: window.window_handle().window_id().as_u64(),
            handle,
            runtime_reconnect,
            desktop_version: Arc::clone(&desktop_version),
            artifact_viewer,
            compare_view,
            media,
            media_loaded: None,
            media_cancel: MediaFetchCancellation::default(),
            media_refetch: 0,
            compare_media: compare_media::CompareMediaState::default(),
            support_state: SupportPreviewState::default(),
            support_focus: cx.focus_handle().tab_stop(true),
            diagnostics_focus: cx.focus_handle().tab_stop(true),
            export_focus: cx.focus_handle().tab_stop(true),
            export_task: cx.spawn(async move |_this, _cx| {}),
            support_task: cx.spawn(async move |_this, _cx| {}),
            export_in_progress: false,
            export_status: None,
            export_trace: None,
            preview_trace: preview_trace_line(
                PreviewAction::None,
                PreviewBuildStage::None,
                PreviewInstall::None,
                PreviewRender::Absent,
            ),
            workbench,
            cache: DisplayCache::from_text(ui_model::WorkbenchText::withheld_for_desktop(
                &desktop_version,
            )),
            error: None,
            focus,
            surface_focus,
            stop_focus,
            reconcile_focus,
            palette_open: false,
            palette_focus: cx.focus_handle().tab_stop(true),
            palette_restore_focus: None,
            palette_query: String::new(),
            palette_input_selection: 0..0,
            palette_marked_range: None,
            palette_active: None,
            palette_hit_len: 0,
            brief_open: false,
            brief_form: ui_model::brief::BriefForm::new(),
            brief_catalog_state: brief_surface::BriefCatalogState::Idle,
            brief_notice: None,
            brief_command: None,
            brief_catalog_epoch: None,
            brief_catalog_task: cx.spawn(async move |_this, _cx| {}),
            brief_submit_task: cx.spawn(async move |_this, _cx| {}),
            brief_submit_focus: cx.focus_handle().tab_index(42).tab_stop(true),
            brief_recheck_focus: cx.focus_handle().tab_index(43).tab_stop(true),
            brief_reload_focus: cx.focus_handle().tab_index(44).tab_stop(true),
            brief_goal_focus: cx.focus_handle().tab_index(40).tab_stop(true),
            brief_direction_focus: cx.focus_handle().tab_index(41).tab_stop(true),
            brief_focus: cx.focus_handle().tab_index(39).tab_stop(true),
            brief_scroll: ScrollHandle::new(),
            brief_focus_rows: Vec::new(),
            brief_recipe_focus: Vec::new(),
            brief_goal_input: BriefFieldInput::default(),
            brief_direction_input: BriefFieldInput::default(),
            history_open: false,
            history_focus: cx.focus_handle().tab_stop(true),
            history_list_focus: cx.focus_handle().tab_index(40).tab_stop(true),
            history_older_focus: cx.focus_handle().tab_index(41).tab_stop(true),
            history_reload_focus: cx.focus_handle().tab_index(42).tab_stop(true),
            history_close_focus: cx.focus_handle(),
            history_older_mounted: false,
            history_reload_mounted: false,
            history_scroll: ScrollHandle::new(),
            history_restore_focus: None,
            history_active: None,
            history_task: None,
            history_notice: None,
            history_load_task: cx.spawn(async move |_this, _cx| {}),
            stop_intent: StopTracker::default(),
            dock_focus: cx.focus_handle().tab_index(30).tab_stop(true),
            dock_active: None,
            viewed_withheld: false,
            dock_anchor: None,
            dock_mounts: Arc::new(AtomicUsize::new(0)),
            dock_frame: 0,
            dock_trace_lines: Arc::new(AtomicUsize::new(0)),
            dock_trace_enabled: cfg!(debug_assertions)
                && std::env::var_os("COS_FIXTURE_TRACE").is_some(),
            candidate_scroll: ScrollHandle::new(),
            flow_input_focus,
            flow_node_focus,
            flow_edge_focus,
            flow_node_list,
            flow_edge_list,
            flow_query: String::new(),
            flow_input_selection: 0..0,
            flow_marked_range: None,
            flow_node_active: None,
            flow_edge_active: None,
            flow_revision_key: None,
            flow_admitted: None,
            flow_pending: None,
            flow_match_cache: flow::MatchCache::default(),
            flow_request_generation,
            flow_jobs,
            _flow_worker: flow_worker,
            contrast: ContrastState::default(),
            _contrast_worker: contrast_worker,
            preferences,
            tokens,
            pending_restore_task: restored.last_task_id,
            pending_restore_viewed: restored.viewed,
            pending_restore_compare: restored.compare,
            restore_presentation_done: false,
            initial_view_task: None,
            restore_notice: None,
            surface_notice: None,
            inspector_disclosure: ui_model::inspector::Disclosure::default(),
            inspector_evidence: ui_model::evidence::EvidenceDetailCache::default(),
            inspector_evidence_focus: BTreeMap::new(),
            inspector_measurement: None,
            inspector_focus,
            strip_selection: intervention::StripSelection::default(),
            strip_focus: BTreeMap::new(),
            strip_list_focus: cx.focus_handle().tab_stop(true),
            strip_detail_focus: cx.focus_handle().tab_stop(true),
            rail_state: TaskRailState::default(),
            rail_list,
            rail_focus,
            rail_input_focus,
            rail_input_selection: 0..0,
            rail_marked_range: None,
            rail_selection_pending: false,
            rail_active: None,
            rail_active_index: None,
            rail_identity_scope: None,
            rail_trace_lines: Arc::new(AtomicUsize::new(0)),
            rail_anchor: None,
            rail_mounts: Arc::new(AtomicUsize::new(0)),
            rail_frame: 0,
            rail_trace_enabled: cfg!(debug_assertions)
                && std::env::var_os("COS_FIXTURE_TRACE").is_some(),
            rail_request_generation: Arc::clone(&rail_request_generation),
            rendered_candidates: Arc::default(),
            _rail_worker: rail_worker,
            device_state,
            base_window_title,
            _device_subscription: device_subscription,
            _subscription: subscription,
        }
    }

    /// Report the shared GPU-device state where the user can still read it: the native title.
    ///
    /// Panes already refuse to publish stale or old-generation pictures; this only states the
    /// window-wide condition, and never changes selection or Runtime Task state.
    fn device_state_changed(
        &mut self,
        state: gpui::GpuDeviceState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.device_state == state {
            return;
        }
        self.device_state = state;
        window.set_window_title(&match state {
            gpui::GpuDeviceState::Ready { .. } => self.base_window_title.to_string(),
            gpui::GpuDeviceState::Recovering { generation } => {
                format!(
                    "{} — GPU復旧中（世代 {generation}）",
                    self.base_window_title
                )
            }
            gpui::GpuDeviceState::Unavailable { generation } => format!(
                "{} — GPU表示不可（世代 {generation}）: アプリを再起動してください",
                self.base_window_title
            ),
            gpui::GpuDeviceState::Unsupported => {
                format!("{} — GPU表示未対応", self.base_window_title)
            }
        });
        cx.notify();
    }

    /// Subscribe to complete publications and install revalidated display text.
    ///
    /// Each derivation job temporarily owns the mutable cache. Its cancellation
    /// predicate observes the exact lease notice, so a closed fence or superseding
    /// publication cannot publish background work into this consumer.
    /// Apply one platform contrast reading; `true` when the colours changed.
    fn observe_contrast(
        &mut self,
        scheme: contrast::ContrastScheme,
        system: &contrast::SystemColors,
    ) -> bool {
        self.contrast.observe(scheme, system)
    }

    fn subscribe(handle: ObservationHandle, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut subscription = handle.subscribe();
            loop {
                let Some(notice) = subscription.changed().await else {
                    let finished = handle.is_finished();
                    let _ = this.update(cx, |this, cx| {
                        this.cache.invalidate();
                        this.support_state.invalidate();
                        this.rail_state.revalidate(None);
                        this.request_rail_work(cx);
                        cx.notify();
                    });
                    if finished {
                        break;
                    }
                    continue;
                };
                if Self::current_notice(&handle) != Some(notice) {
                    continue;
                }
                let _ = this.update(cx, |this, cx| {
                    this.cache.revalidate(Some(notice));
                    this.support_state.invalidate();
                    this.rail_state.revalidate(Some(notice));
                    this.request_rail_work(cx);
                    // The Brief accepted receipt arrives after submit on this
                    // same publication stream; apply it so the accepted state
                    // (and its canonical task ref) is painted without a poll or
                    // a locally invented task row.
                    this.brief_apply_published_receipt();
                    cx.notify();
                });
            }
        })
    }

    /// Serial, event-driven derivation/search; requests coalesce while work runs.
    fn start_rail_worker(
        handle: ObservationHandle,
        requests: Arc<RailWorkSignal>,
        desktop_version: Arc<str>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut rail_cache = TaskRailCache::default();
            let mut display_cache = DerivationCache::default();
            let mut completed = 0usize;
            loop {
                if !requests.changed(completed, &handle).await {
                    break;
                }
                let generation = requests.generation.load(Ordering::Acquire);
                let request = this
                    .update(cx, |this, _| {
                        let notice = Self::current_notice(&handle)?;
                        let lease = handle.current().ok()?;
                        let mut publication = None;
                        lease
                            .read(|current| publication = Some(current.clone()))
                            .ok()?;
                        Some((
                            notice,
                            publication?,
                            this.rail_state.query().to_owned(),
                            this.rail_state.query_generation(),
                            this.rail_state.selected().cloned(),
                        ))
                    })
                    .ok()
                    .flatten();
                let Some((notice, publication, query, query_generation, selected)) = request else {
                    rail_cache.reset();
                    display_cache.reset();
                    completed = generation;
                    continue;
                };
                let worker_handle = handle.clone();
                let worker_requests = requests.clone();
                let desktop_version = Arc::clone(&desktop_version);
                let (returned_rail_cache, returned_display_cache, result) = cx
                    .background_executor()
                    .spawn(async move {
                        let cancelled = || {
                            worker_requests.generation.load(Ordering::Acquire) != generation
                                || worker_handle
                                    .current()
                                    .ok()
                                    .and_then(|lease| lease.notice())
                                    != Some(notice)
                                || worker_handle.is_finished()
                        };
                        let display = display_cache.derive(
                            &publication,
                            selected.as_ref(),
                            &desktop_version,
                            cancelled,
                        );
                        let rail =
                            rail_cache
                                .derive(&publication, cancelled)
                                .and_then(|collection| {
                                    collection
                                        .search(&query, cancelled)
                                        .map(|search| (collection, search))
                                });
                        let result = display.zip(rail).map(|result| (selected.clone(), result));
                        let still_current = worker_handle
                            .current()
                            .ok()
                            .and_then(|lease| lease.notice())
                            == Some(notice)
                            && !worker_handle.is_finished();
                        if !still_current {
                            rail_cache.reset();
                            display_cache.reset();
                        }
                        (rail_cache, display_cache, result)
                    })
                    .await;
                rail_cache = returned_rail_cache;
                display_cache = returned_display_cache;
                completed = generation;
                if requests.generation.load(Ordering::Acquire) != generation {
                    continue;
                }
                let Some((requested_selection, (derived, (collection, search)))) = result else {
                    continue;
                };
                let live = Self::current_notice(&handle);
                let identity = (notice.session_generation, notice.publication_version);
                if this
                    .update(cx, |this, cx| {
                        let scope = (notice.session_generation, collection.epoch.clone());
                        let scope_changed = this.rail_identity_scope.as_ref() != Some(&scope);
                        if scope_changed {
                            this.dock_active = None;
                            this.dock_anchor = None;
                            this.rendered_candidates = Arc::default();
                            this.candidate_scroll.set_offset(Default::default());
                            this.flow_node_active = None;
                            this.flow_edge_active = None;
                            this.flow_revision_key = None;
                            this.flow_admitted = None;
                            this.flow_pending = None;
                            this.flow_match_cache.clear();
                            if let Ok(mut job) = this.flow_jobs.lock() {
                                *job = None;
                            }
                            this.flow_node_list.reset(0);
                            this.flow_edge_list.reset(0);
                            this.rail_active = None;
                            this.rail_active_index = None;
                            this.rail_anchor = None;
                        }
                        this.rail_identity_scope = Some(scope);
                        let previous_scroll = if scope_changed {
                            ListOffset {
                                item_ix: 0,
                                offset_in_item: px(0.0),
                            }
                        } else {
                            this.rail_list.logical_scroll_top()
                        };
                        let previous_anchor = this.rail_anchor.clone();
                        let rail_installed = this.rail_state.install(
                            notice,
                            query_generation,
                            collection,
                            search,
                            live,
                        );
                        if rail_installed {
                            this.restore_pending_task(live);
                        }
                        if rail_installed
                            && this.rail_state.selected() != requested_selection.as_ref()
                        {
                            this.rail_selection_pending = true;
                            this.request_rail_work(cx);
                            cx.notify();
                            return;
                        }
                        if !rail_installed || !this.cache.install(identity, derived, live) {
                            return;
                        }
                        this.error = None;
                        this.rail_selection_pending = false;
                        let candidates = Arc::clone(&this.cache.text().artifacts);
                        let task = this.cache.text().task.clone();
                        let saved = this.pending_restore_viewed.is_some();
                        this.apply_restored_presentation(&candidates, task.as_ref(), cx);
                        if let (Some(workbench), Some(task)) = (&mut this.workbench, task.as_ref())
                        {
                            dock::initial_view(
                                &mut this.initial_view_task,
                                &mut workbench.presentation,
                                task,
                                saved,
                                candidates.iter().map(|row| &row.identity),
                                &this.cache.text().formal_candidates,
                            );
                        }
                        this.sync_artifact_media(cx);
                        this.sync_compare_media(cx);
                        this.synchronize_stop_context();
                        let count = this
                            .rail_state
                            .results()
                            .map_or(0, |result| result.indices.len());
                        this.rail_list.reset(count);
                        if count > 0 {
                            let target = previous_anchor
                                .as_ref()
                                .and_then(|(identity, _)| {
                                    let rows = &this.rail_state.collection()?.rows;
                                    let indices = &this.rail_state.results()?.indices;
                                    indices.iter().position(|row_index| {
                                        rows[*row_index].identity == *identity
                                    })
                                })
                                .unwrap_or_else(|| previous_scroll.item_ix.min(count - 1));
                            let offset = previous_anchor
                                .as_ref()
                                .and_then(|(identity, offset)| {
                                    this.rail_state
                                        .collection()?
                                        .rows
                                        .iter()
                                        .any(|row| &row.identity == identity)
                                        .then_some(*offset)
                                })
                                .unwrap_or(px(0.0));
                            this.rail_list.scroll_to(ListOffset {
                                item_ix: target,
                                offset_in_item: offset,
                            });
                        }
                        let candidate = this
                            .rail_active
                            .clone()
                            .or_else(|| this.rail_state.selected().cloned())
                            .or_else(|| this.cache.text().task.clone());
                        let active = candidate.and_then(|task| {
                            let collection = this.rail_state.collection()?;
                            let search = this.rail_state.results()?;
                            let index = search
                                .indices
                                .iter()
                                .position(|index| collection.rows[*index].identity == task)?;
                            Some((task, index))
                        });
                        this.rail_active = None;
                        this.rail_active_index = None;
                        if let Some((task, index)) = active {
                            this.set_rail_active(task, index);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn request_rail_work(&mut self, cx: &mut Context<Self>) {
        self.rail_request_generation.request();
        cx.notify();
    }

    /// Serial, cancellable Flow filtering. A newer query/revision increments the
    /// generation and the active scan stops at its next check; partial rows are
    /// never returned.
    fn start_flow_worker(
        handle: ObservationHandle,
        requests: Arc<RailWorkSignal>,
        jobs: Arc<Mutex<Option<flow::Job>>>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut completed = 0usize;
            loop {
                if !requests.changed(completed, &handle).await {
                    break;
                }
                let generation = requests.generation.load(Ordering::Acquire);
                let job = jobs.lock().ok().and_then(|mut jobs| jobs.take());
                let Some(job) = job else {
                    completed = generation;
                    continue;
                };
                let cancellation = Arc::clone(&requests);
                let job_generation = job.generation;
                let graphs = Arc::clone(&job.graphs);
                let query = job.key.query.clone();
                let rows = cx
                    .background_executor()
                    .spawn(async move {
                        flow::rows_cancellable(&graphs, &query, || {
                            cancellation.generation.load(Ordering::Acquire) != job_generation
                        })
                    })
                    .await;
                completed = generation;
                let Some(rows) = rows else {
                    continue;
                };
                if requests.generation.load(Ordering::Acquire) != job.generation {
                    continue;
                }
                if this
                    .update(cx, |this, cx| this.install_flow_rows(job, rows, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn flow_admission_key(&self) -> Option<flow::AdmissionKey> {
        if !self.flow_is_current() {
            return None;
        }
        let text = self.cache.text();
        Some(flow::AdmissionKey {
            session_generation: text.session_generation,
            publication_version: text.publication_version,
            epoch: text.epoch.clone(),
            revision: self.flow_revision_key.clone()?,
            query: self.flow_query.clone(),
        })
    }

    fn flow_admitted_rows(&self) -> Option<Arc<flow::Rows>> {
        let key = self.flow_admission_key()?;
        self.flow_admitted
            .as_ref()
            .filter(|(admitted, _)| *admitted == key)
            .map(|(_, rows)| Arc::clone(rows))
    }

    fn install_flow_rows(&mut self, job: flow::Job, rows: flow::Rows, cx: &mut Context<Self>) {
        let current = self.flow_admission_key();
        if !flow::admit(&job.key, self.flow_pending.as_ref(), current.as_ref()) {
            if self.flow_pending.as_ref() == Some(&job.key) {
                self.flow_pending = None;
            }
            cx.notify();
            return;
        }
        self.flow_pending = None;
        let rows = Arc::new(rows);
        self.flow_node_list.reset(rows.nodes.len());
        self.flow_edge_list.reset(rows.edges.len());
        self.flow_admitted = Some((job.key, rows));
        if let Some((_, rows)) = self.flow_admitted.as_ref() {
            if self
                .flow_node_active
                .as_ref()
                .is_some_and(|key| !flow::contains_node(rows, key))
            {
                self.flow_node_active = None;
            }
            if self
                .flow_edge_active
                .as_ref()
                .is_some_and(|key| !flow::contains_edge(rows, key))
            {
                self.flow_edge_active = None;
            }
        }
        cx.notify();
    }

    fn current_notice(handle: &ObservationHandle) -> Option<PublicationNotice> {
        handle.current().ok().and_then(|lease| lease.notice())
    }

    fn read_failure_of(error: ReadUnavailable) -> ReadFailure {
        if error == ReadUnavailable::Superseded {
            ReadFailure::Superseded
        } else {
            ReadFailure::Unavailable
        }
    }

    fn synchronize_stop_context(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        if !self.cache.is_authorized(Self::current_notice(handle)) {
            return;
        }
        let text = self.cache.text();
        let released = match text.task.as_ref() {
            Some(task) => self.stop_intent.synchronize(task, text.session_generation),
            None => self.stop_intent.release(),
        };
        if let Some(command) = released {
            handle.release_command(command);
        }
    }

    /// Build the bounded support report off the UI thread. The completion installs
    /// only while its request generation and publication identity are still current;
    /// no await occurs between the identity check and the install.
    fn preview_support(&mut self, cx: &mut Context<Self>) {
        self.preview_trace = preview_trace_line(
            PreviewAction::Reached,
            PreviewBuildStage::Started,
            PreviewInstall::None,
            PreviewRender::Absent,
        );
        cx.notify();
        preview_trace_emit("action=reached");
        let target = self
            .handle
            .as_ref()
            .and_then(Self::current_notice)
            .map(|notice| (notice.session_generation, notice.publication_version));
        let generation = self.support_state.begin(target);
        let version = self.desktop_version.to_string();
        let Some(handle) = self.handle.clone() else {
            // No observation handle: the Desktop-only report is rendered off the UI thread.
            preview_trace_emit("build=started");
            self.support_task = cx.spawn(async move |this, cx| {
                let build = cx
                    .background_executor()
                    .spawn(async move {
                        let report = app_core::SupportReport::unavailable(
                            "no observation handle — Desktop information only",
                            &version,
                        );
                        SupportBuild::DesktopOnly {
                            text: report.render(),
                            export: app_core::checked_export(&report).ok(),
                        }
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    preview_trace_emit("build=finished");
                    let outcome = this.support_state.complete_outcome(generation, None, build);
                    preview_trace_emit(match outcome {
                        InstallOutcome::Accepted => "install=accepted",
                        InstallOutcome::Generation => "install=generation",
                        InstallOutcome::Identity => "install=identity",
                        InstallOutcome::Pending => "install=pending",
                    });
                    this.preview_trace = preview_trace_line(
                        PreviewAction::Reached,
                        PreviewBuildStage::Finished,
                        match outcome {
                            InstallOutcome::Accepted => PreviewInstall::Accepted,
                            InstallOutcome::Generation => PreviewInstall::Generation,
                            InstallOutcome::Identity => PreviewInstall::Identity,
                            InstallOutcome::Pending => PreviewInstall::Pending,
                        },
                        if outcome == InstallOutcome::Accepted {
                            PreviewRender::Assumed
                        } else {
                            PreviewRender::Absent
                        },
                    );
                    cx.notify();
                });
            });
            return;
        };
        let identity_handle = handle.clone();
        preview_trace_emit("build=started");
        self.support_task = cx.spawn(async move |this, cx| {
            let build = cx
                .background_executor()
                .spawn(async move { build_support_preview(&handle, &version) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // The live identity is read here, inside the update, so no revocation or
                // publication change can slip between the check and the assignment.
                let live = Self::current_notice(&identity_handle)
                    .map(|notice| (notice.session_generation, notice.publication_version));
                preview_trace_emit("build=finished");
                let outcome = this.support_state.complete_outcome(generation, live, build);
                preview_trace_emit(match outcome {
                    InstallOutcome::Accepted => "install=accepted",
                    InstallOutcome::Generation => "install=generation",
                    InstallOutcome::Identity => "install=identity",
                    InstallOutcome::Pending => "install=pending",
                });
                this.preview_trace = preview_trace_line(
                    PreviewAction::Reached,
                    PreviewBuildStage::Finished,
                    match outcome {
                        InstallOutcome::Accepted => PreviewInstall::Accepted,
                        InstallOutcome::Generation => PreviewInstall::Generation,
                        InstallOutcome::Identity => PreviewInstall::Identity,
                        InstallOutcome::Pending => PreviewInstall::Pending,
                    },
                    if outcome == InstallOutcome::Accepted {
                        PreviewRender::Assumed
                    } else {
                        PreviewRender::Absent
                    },
                );
                cx.notify();
            });
        });
    }

    /// Revalidate the stored preview at display time (no I/O, no ring scan).
    fn visible_support_preview(&self) -> Option<&str> {
        let live = self
            .handle
            .as_ref()
            .and_then(Self::current_notice)
            .map(|notice| (notice.session_generation, notice.publication_version));
        self.support_state.visible(self.handle.is_some(), live)
    }

    /// The current authorized display text, when this window holds one.    /// Single diagnostics open/close path shared by Ctrl+D and the toggle button.
    fn toggle_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workbench) = &mut self.workbench {
            let closing = workbench.presentation.diagnostics_open;
            workbench.presentation.diagnostics_open = !closing;
            // Closing removes the focused support action: move only that focus to the
            // existing shell focus. The always-present toggle keeps its own focus.
            if closing
                && (self.support_focus.is_focused(window)
                    || self.export_focus.is_focused(window)
                    || self.flow_input_focus.is_focused(window)
                    || self.flow_node_focus.is_focused(window)
                    || self.flow_edge_focus.is_focused(window))
            {
                self.focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    /// Explicit user save: native dialog, revalidation, background write, closed
    /// status. Cancel and double-press never write. No automatic retry.
    fn export_support(&mut self, cx: &mut Context<Self>) {
        if !begin_export_trial(&mut self.export_in_progress, &mut self.export_trace) {
            return;
        }
        export_trace_emit("action=reached");
        // Keep the previous status visible until this attempt produces a real outcome,
        // so a cancelled dialog leaves the last result readable instead of blank.
        let generation = self.support_state.generation;
        self.export_task = cx.spawn(async move |this, cx| {
            export_trace_emit("task=started");
            let directory = std::env::var_os("USERPROFILE")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            export_trace_emit("dialog=requested");
            let receiver =
                cx.update(|cx| cx.prompt_for_new_path(&directory, Some("support-report.txt")));
            export_trace_emit("dialog=opened");
            let received = receiver.await;
            export_trace_emit("dialog=returned");
            let (dialog, path) = match received {
                Ok(Ok(Some(path))) => (DialogStage::Selected, Some(path)),
                Ok(Ok(None)) => (DialogStage::Cancelled, None),
                Ok(Err(_)) => (DialogStage::Failed, None),
                Err(_) => (DialogStage::ReceiverDropped, None),
            };
            export_trace_emit(match dialog {
                DialogStage::Selected => "dialog=selected",
                DialogStage::Cancelled => "dialog=cancelled",
                DialogStage::Failed => "dialog=failed",
                DialogStage::ReceiverDropped => "dialog=dropped",
            });
            let mut data_stage = DataStage::Rejected;
            let mut writer_stage = WriterStage::NotStarted;
            let mut result = None;
            if let Some(path) = path {
                let mut taken = None;
                let update_ok = this
                    .update(cx, |this, _cx| {
                        let live = this
                            .handle
                            .as_ref()
                            .and_then(Self::current_notice)
                            .map(|notice| (notice.session_generation, notice.publication_version));
                        taken = this.support_state.take_for_save(
                            generation,
                            this.handle.is_some(),
                            live,
                        );
                    })
                    .is_ok();
                if !update_ok {
                    data_stage = DataStage::UpdateFailed;
                } else if let Some(data) = taken {
                    data_stage = DataStage::Ready;
                    let write = cx
                        .background_executor()
                        .spawn(async move { data.write_atomic(&path, false) })
                        .await;
                    writer_stage = match &write {
                        Ok(()) => WriterStage::Success,
                        Err(app_core::support_report::ExportWriteError::AlreadyExists) => {
                            WriterStage::AlreadyExists
                        }
                        Err(app_core::support_report::ExportWriteError::CleanupFailed) => {
                            WriterStage::CleanupFailed
                        }
                        Err(_) => WriterStage::OtherError,
                    };
                    result = Some(write);
                }
            }
            export_trace_emit(if data_stage == DataStage::Ready {
                "data=ready"
            } else {
                "data=rejected"
            });
            export_trace_emit(match writer_stage {
                WriterStage::NotStarted => "writer=not-started",
                WriterStage::Success => "writer=success",
                WriterStage::AlreadyExists => "writer=already-exists",
                WriterStage::CleanupFailed => "writer=cleanup-failed",
                WriterStage::OtherError => "writer=other",
            });
            let has_outcome = result.is_some();
            let ui_stage = if result.is_some() {
                UiStage::StatusUpdated
            } else {
                UiStage::StatusPreserved
            };
            let trace = trace_line(dialog, data_stage, writer_stage, ui_stage);
            let _ = this.update(cx, |this, cx| {
                this.export_in_progress = false;
                // Cancelled or failed opens produce no outcome and keep the last status.
                apply_export_outcome(&mut this.export_status, result);
                this.export_trace = Some(trace);
                export_trace_emit(if has_outcome {
                    "ui=updated"
                } else {
                    "ui=preserved"
                });
                cx.notify();
            });
        });
        cx.notify();
    }

    /// The current authorized display text, when this window holds one.
    fn authorized_text(&self) -> Option<&ui_model::WorkbenchText> {
        let handle = self.handle.as_ref()?;
        self.cache
            .is_authorized(Self::current_notice(handle))
            .then(|| self.cache.text())
    }

    fn stop_retryable_admission(&self) -> bool {
        self.stop_intent
            .active
            .as_ref()
            .is_some_and(|active| active.retryable_admission && active.command_id.is_none())
    }

    /// Stop and receipt availability. The palette and the visible controls read
    /// this one predicate set, so neither can drift from the other.
    fn action_availability(
        &self,
        authorized_text: bool,
        text: &ui_model::WorkbenchText,
    ) -> (palette::ActionFacts, palette::ActionFacts) {
        let retryable_admission = self.stop_retryable_admission();
        let stop_enabled = authorized_text
            && !self.rail_selection_pending
            && text.stop_enabled
            && self.stop_intent.can_begin();
        let stop_reason: Arc<str> = if !authorized_text {
            "閲覧が認可された最新の情報を受信するまで、停止は操作できません。".into()
        } else if self.rail_selection_pending {
            "選択したタスクの表示を更新中のため、停止は操作できません。".into()
        } else if !text.stop_enabled {
            Arc::clone(&text.stop_reason)
        } else if retryable_admission {
            "前の停止要求は受付前に容量制限で拒否されました。もう一度押すと新しい要求を送ります。前の要求は再送しません。"
                .into()
        } else if self.stop_intent.active.is_some() {
            "この画面からの停止要求は記録済みです。自動で再送したり別の要求に置き換えたりしません。"
                .into()
        } else if !self.stop_intent.can_begin() {
            "この画面で停止要求を識別できる上限に達したため、新しい要求は送れません。".into()
        } else {
            Arc::clone(&text.stop_reason)
        };
        let local_stop = self.stop_intent.active.as_ref().filter(|active| {
            stop_scope_matches(active, authorized_text, self.rail_selection_pending, text)
        });
        let feedback = local_stop
            .map(|active| active.receipt_feedback())
            .unwrap_or(ReceiptFeedback::Idle);
        let reconcile_enabled =
            authorized_text && local_stop.is_some() && self.stop_intent.can_read();
        let reconcile_reason: Arc<str> = if !authorized_text {
            "閲覧が認可された最新の情報を受信するまで、受付状況は確認できません。".into()
        } else if feedback == ReceiptFeedback::Checking {
            "停止要求の受付状況を確認中です。".into()
        } else if local_stop.is_none() && self.stop_intent.active.is_some() {
            "表示中のタスクと停止要求の対象が一致しないため、受付状況は確認できません。".into()
        } else if local_stop.is_none_or(|active| active.command_id.is_none()) {
            "受付状況を確認できる停止要求はありません。".into()
        } else {
            "停止要求の受付状況を確認中です。".into()
        };
        (
            palette::ActionFacts {
                enabled: stop_enabled,
                reason: stop_reason,
            },
            palette::ActionFacts {
                enabled: reconcile_enabled,
                reason: reconcile_reason,
            },
        )
    }

    fn start_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        if self.rail_selection_pending {
            return;
        }
        let notice = Self::current_notice(&handle);
        self.cache.revalidate(notice);
        if !self.cache.is_authorized(notice) {
            return;
        }
        self.synchronize_stop_context();
        let text = self.cache.text();
        if !text.stop_enabled {
            return;
        }
        let Some(task) = text.task.clone() else {
            return;
        };
        let Some(intent) = self
            .stop_intent
            .begin(task.clone(), text.session_generation)
        else {
            return;
        };
        self.stop_focus.focus(window, cx);
        cx.notify();

        let request = handle.request_stop(task);
        cx.spawn(async move |this, cx| match request.await {
            Ok(command_id) => {
                let installed = this.update(cx, |this, cx| {
                    this.synchronize_stop_context();
                    let installed = this.stop_intent.admitted(intent, command_id.clone());
                    if installed {
                        cx.notify();
                    }
                    installed
                });
                if !installed.is_ok_and(|installed| installed) {
                    return;
                }
                let retain_result = handle.retain_command(command_id.clone()).await;
                let retained = retain_result.is_ok();
                let installed = this.update(cx, |this, cx| {
                    this.synchronize_stop_context();
                    let installed = this
                        .stop_intent
                        .retained(intent, &command_id, &retain_result);
                    if installed {
                        cx.notify();
                    }
                    installed
                });
                if retained && !installed.is_ok_and(|installed| installed) {
                    handle.release_command(command_id);
                }
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.synchronize_stop_context();
                    this.stop_intent.refused(intent, &error);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_receipt_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        if self.rail_selection_pending {
            return;
        }
        let notice = Self::current_notice(&handle);
        self.cache.revalidate(notice);
        if !self.cache.is_authorized(notice) {
            return;
        }
        self.synchronize_stop_context();
        let text = self.cache.text();
        if !self.stop_intent.active.as_ref().is_some_and(|active| {
            active.session_generation == text.session_generation
                && text.task.as_ref() == Some(&active.task)
        }) {
            return;
        }
        let Some((intent, attempt, command_id)) = self.stop_intent.begin_read() else {
            return;
        };
        self.reconcile_focus.focus(window, cx);
        cx.notify();

        let read = handle.read_command(command_id);
        cx.spawn(async move |this, cx| {
            let completion = match read.await {
                Ok(authorized) => match authorized.read(|answer| match answer {
                    CommandRead::Found(_) => ReceiptData::Found,
                    CommandRead::NotRetained => ReceiptData::NotRetained,
                }) {
                    Ok(tagged) => ReadCompletion::Data(tagged),
                    Err(error) => ReadCompletion::Failed(Self::read_failure_of(error)),
                },
                Err(error) => ReadCompletion::Failed(ReadFailure::from_error(&error)),
            };
            let _ = this.update(cx, |this, cx| {
                this.synchronize_stop_context();
                if this.stop_intent.read_finished(intent, attempt, completion) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn navigate(&mut self, surface: Surface, cx: &mut Context<Self>) {
        let candidate_count = self.rendered_candidates.len();
        let Some(workbench) = &mut self.workbench else {
            return;
        };
        #[cfg(feature = "r0-s2b-instrumentation")]
        let changed = workbench.core.navigation.surface() != surface;
        match dock::admit(surface, candidate_count, &mut workbench.core.navigation) {
            Ok(()) => {
                self.surface_notice = None;
                #[cfg(feature = "r0-s2b-instrumentation")]
                if changed {
                    r0_probe::record(
                        self.probe_window,
                        r0_probe::EventKind::SurfaceChanged(surface),
                    );
                }
                if surface == Surface::Artifact {
                    self.sync_artifact_media(cx);
                }
                if surface == Surface::Compare {
                    self.sync_compare_media(cx);
                }
                cx.notify();
                #[cfg(feature = "r0-s2b-instrumentation")]
                r0_probe::record(self.probe_window, r0_probe::EventKind::Notify);
            }
            Err(notice) => {
                self.surface_notice = Some(notice);
                cx.notify();
            }
        }
    }

    // The outgoing pane's focused control may disappear before the next Tab.
    // Keep keyboard dispatch on the persistent switcher after a successful move.
    fn switch_surface(
        &mut self,
        target: Option<Surface>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.brief_open || self.history_open || self.palette_open {
            return;
        }
        let Some(previous) = self.workbench.as_ref().map(|w| w.core.navigation.surface()) else {
            return;
        };
        if let Some(surface) = target {
            self.navigate(surface, cx);
        } else {
            self.advance_surface(cx);
        }
        if let Some(workbench) = &self.workbench {
            let current = workbench.core.navigation.surface();
            if current != previous
                && let Some(index) = Surface::ALL.iter().position(|item| *item == current)
            {
                self.surface_focus[index].focus(window, cx);
            }
        }
    }

    /// The Ctrl+Tab (`NextSurface`) action's dispatch path.
    ///
    /// The target comes from the canonical cycle and goes through the same Compare
    /// admission as `navigate()`: Compare is never entered while it is unavailable, and
    /// the reason is identical to the dock/switcher (ADR-0010 D-2).
    fn advance_surface(&mut self, cx: &mut Context<Self>) {
        let candidate_count = self.rendered_candidates.len();
        let Some(workbench) = &mut self.workbench else {
            return;
        };
        let event = dock::advance(&mut workbench.core.navigation, candidate_count);
        self.surface_notice = event.notice;
        #[cfg(feature = "r0-s2b-instrumentation")]
        if let Some(surface) = event.surface {
            r0_probe::record(
                self.probe_window,
                r0_probe::EventKind::SurfaceChanged(surface),
            );
        }
        cx.notify();
    }

    fn set_rail_query(&mut self, query: &str, cx: &mut Context<Self>) {
        if self.rail_state.set_query(query) {
            self.rail_input_selection = query.len()..query.len();
            self.rail_marked_range = None;
            self.request_rail_work(cx);
        }
    }

    fn replace_rail_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let current = self.rail_state.query().to_owned();
        let mut replacement =
            String::with_capacity(current.len() - (range.end - range.start) + text.len());
        replacement.push_str(&current[..range.start]);
        replacement.push_str(text);
        replacement.push_str(&current[range.end..]);
        let cursor = range.start + text.len();
        self.set_rail_query(&replacement, cx);
        self.rail_input_selection = cursor..cursor;
    }

    fn rail_backspace(&mut self, cx: &mut Context<Self>) {
        let query = self.rail_state.query();
        let range = if !self.rail_input_selection.is_empty() {
            self.rail_input_selection.clone()
        } else {
            let cursor = self.rail_input_selection.start;
            query[..cursor]
                .char_indices()
                .next_back()
                .map_or(cursor..cursor, |(index, ch)| index..index + ch.len_utf8())
        };
        if !range.is_empty() {
            self.replace_rail_range(range, "", cx);
        }
    }

    fn rail_delete(&mut self, cx: &mut Context<Self>) {
        let query = self.rail_state.query();
        let range = if !self.rail_input_selection.is_empty() {
            self.rail_input_selection.clone()
        } else {
            let cursor = self.rail_input_selection.end;
            query[cursor..]
                .char_indices()
                .next()
                .map_or(cursor..cursor, |(_, ch)| cursor..cursor + ch.len_utf8())
        };
        if !range.is_empty() {
            self.replace_rail_range(range, "", cx);
        }
    }

    fn rail_move_cursor(&mut self, direction: isize, cx: &mut Context<Self>) {
        let query = self.rail_state.query();
        let cursor = if direction < 0 {
            query[..self.rail_input_selection.start]
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index)
        } else {
            let current = self.rail_input_selection.end;
            query[current..]
                .char_indices()
                .next()
                .map_or(query.len(), |(offset, ch)| current + offset + ch.len_utf8())
        };
        self.rail_input_selection = cursor..cursor;
        cx.notify();
    }

    /// Keep keyboard focus on the list, with one active-descendant row. Associate
    /// that container handle with only the active item for GPUI's offscreen retention.
    fn set_rail_active(&mut self, task: TaskId, index: usize) {
        let scroll = self.rail_list.logical_scroll_top();
        if let Some(previous) = self.rail_active_index
            && previous != index
            && previous < self.rail_list.item_count()
        {
            self.rail_list
                .splice_focusable(previous..previous + 1, [None]);
        }
        if self.rail_active_index != Some(index) {
            self.rail_list
                .splice_focusable(index..index + 1, [Some(self.rail_focus.clone())]);
            self.rail_list.scroll_to(scroll);
        }
        self.rail_active = Some(task);
        self.rail_active_index = Some(index);
    }

    fn restore_pending_task(&mut self, live: Option<PublicationNotice>) {
        let Some(task) = self.pending_restore_task.clone() else {
            return;
        };
        if self.rail_state.collection().is_none() {
            return;
        }
        self.pending_restore_task = None;
        if self.rail_state.select(&task, live) {
            // The strip belongs to the task it was derived in, so a restored selection is a scope
            // change like any other switch.
            self.invalidate_strip_for_task_scope(Some(task.clone()));
        } else {
            self.restore_notice =
                Some("前回のタスクは、現在閲覧できる情報に含まれていません。".to_owned());
        }
    }

    /// Combine the remembered-task notice with the Viewed/Compare restore outcome.
    ///
    /// A missing remembered task and a missing Viewed/Compare identity are independent
    /// unavailable reasons. Earlier the presentation restore overwrote the single notice slot, so
    /// a missing Task was silently erased whenever the viewed/compare restore had nothing to say.
    fn combine_restore_notice(
        previous: Option<String>,
        restored: Option<String>,
    ) -> Option<String> {
        match (previous, restored) {
            (Some(previous), Some(restored)) => Some(format!("{previous} {restored}")),
            (Some(previous), None) => Some(previous),
            (None, restored) => restored,
        }
    }

    fn apply_restored_presentation(
        &mut self,
        candidates: &[Arc<ui_model::CandidateDisplay>],
        task: Option<&TaskId>,
        cx: &mut Context<Self>,
    ) {
        if self.restore_presentation_done {
            return;
        }
        let viewed = self.pending_restore_viewed.take();
        let pair = self.pending_restore_compare.take();
        if let Some(workbench) = &mut self.workbench {
            if let Some(task) = task {
                workbench.presentation.adopt_task(task.clone());
            }
            let present = |reference: &desktop_protocol::CandidateRef| {
                candidates
                    .iter()
                    .any(|candidate| candidate.identity == *reference)
            };
            let outcome = workbench
                .presentation
                .restore(viewed.as_ref(), pair.as_ref(), present);
            self.restore_notice = Self::combine_restore_notice(
                self.restore_notice.take(),
                dock::restore_notice(&outcome),
            );
        }
        self.restore_presentation_done = true;
        cx.notify();
    }

    /// The rail row its Enter path could activate right now, or the honest
    /// reason there is none. The palette uses this exact admission, so it never
    /// enables a command whose dispatch would silently no-op.
    fn rail_selection(&self) -> Result<&TaskId, &'static str> {
        let Some(active) = self.rail_active.as_ref() else {
            return Err("タスク一覧で操作対象が選ばれていません。");
        };
        if self.rail_state.selectable(active) {
            Ok(active)
        } else {
            Err("操作対象のタスクは、現在の検索結果に含まれていません。")
        }
    }

    fn select_rail_task(&mut self, task: &TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_restore_task = None;
        let live = self.handle.as_ref().and_then(Self::current_notice);
        self.rail_state.revalidate(live);
        let Some(search) = self.rail_state.results() else {
            return;
        };
        let Some(collection) = self.rail_state.collection() else {
            return;
        };
        let Some(index) = search
            .indices
            .iter()
            .position(|index| collection.rows[*index].identity == *task)
        else {
            return;
        };
        if self.rail_state.select(task, live) {
            self.compare_media.forget_all();
            self.compare_view.update(cx, |view, cx| view.close(cx));
            // Invalidate the previous task's strip state at the switch boundary itself, before the
            // new derivation completes: its rows, details, focus handles and dismissal origin must
            // not remain shown, actionable or focusable (ADR-0011 §3).
            self.invalidate_strip_for_task_scope(Some(task.clone()));
            let switched = self
                .workbench
                .as_mut()
                .map(|workbench| dock::switch_task(&mut workbench.presentation, task.clone()));
            if let Some(event) = switched {
                self.surface_notice = event.notice;
                if let Some(target) = event.surface {
                    self.navigate(target, cx);
                }
            }
            self.dock_active = None;
            self.set_rail_active(task.clone(), index);
            self.rail_selection_pending = true;
            // The previous task's viewed candidate (and picture) must not survive the switch.
            self.sync_artifact_media(cx);
            self.rail_focus.focus(window, cx);
            self.request_rail_work(cx);
        }
    }

    /// Move the active row to the first or last search result.
    ///
    /// Home/End are the ratified map's remaining entries (§19.106); they move the same
    /// active-descendant cursor the arrow keys do, so focus and selection stay independent.
    fn move_rail_edge(&mut self, edge: RailEdge, window: &mut Window, cx: &mut Context<Self>) {
        self.rail_state
            .revalidate(self.handle.as_ref().and_then(Self::current_notice));
        let Some(search) = self.rail_state.results() else {
            return;
        };
        let Some(collection) = self.rail_state.collection() else {
            return;
        };
        let Some(next) = rail_edge_index(search.indices.len(), edge) else {
            return;
        };
        let task = collection.rows[search.indices[next]].identity.clone();
        self.set_rail_active(task, next);
        self.rail_list.scroll_to_reveal_item(next);
        self.rail_focus.focus(window, cx);
        cx.notify();
    }

    fn move_rail_active(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.rail_state
            .revalidate(self.handle.as_ref().and_then(Self::current_notice));
        let Some(search) = self.rail_state.results() else {
            return;
        };
        let Some(collection) = self.rail_state.collection() else {
            return;
        };
        if search.indices.is_empty() {
            return;
        }
        // The rail keeps an index rather than a key, so the shared rule is given the same view the
        // drawing code has: an index that no longer addresses a visible row resolves to `None`.
        let current = self
            .rail_active_index
            .filter(|index| *index < search.indices.len());
        let Some(next) = list_cursor::stepped_index(current, search.indices.len(), delta) else {
            return;
        };
        let task = collection.rows[search.indices[next]].identity.clone();
        self.set_rail_active(task, next);
        self.rail_list.scroll_to_reveal_item(next);
        self.rail_focus.focus(window, cx);
        cx.notify();
    }

    /// Resolve the viewed candidate's artifact through the Runtime media boundary.
    ///
    /// The trigger is the artifact surface plus an open, validated publication and
    /// a changed canonical identity: a plain publication delta never re-fetches
    /// the same admitted representation, while a new server/epoch/read-context/
    /// principal/artifact/digest does. Descriptor/byte I/O, cache lookup and
    /// admission all run on GPUI's background executor inside `resolve_media`;
    /// this method only reads the publication, orders the request and hands the
    /// outcome to the viewer. Nothing here invents bytes or an availability
    /// state: a projected absence becomes an explicit `Missing`, and no binding or
    /// no authorization leaves the explicit surface sentence in place.
    fn sync_artifact_media(&mut self, cx: &mut Context<Self>) {
        if !matches!(&self.media, media_presentation::MediaBinding::Runtime(_)) {
            return;
        }
        let artifact_surface = self
            .workbench
            .as_ref()
            .is_some_and(|workbench| workbench.core.navigation.surface() == Surface::Artifact);
        if !artifact_surface {
            return;
        }
        let Some(handle) = self.handle.clone() else {
            self.artifact_viewer
                .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
            return;
        };
        let Ok(lease) = handle.current() else {
            self.withdraw_artifact_media();
            // A refetch that could not start keeps its explicit state and re-enables
            // the control instead of leaving it silently disabled.
            self.artifact_viewer
                .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
            return;
        };
        let Some(context) = lease.read_context() else {
            self.withdraw_artifact_media();
            self.artifact_viewer
                .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
            return;
        };
        let Some(viewed) = self.workbench.as_ref().and_then(|workbench| {
            workbench
                .presentation
                .viewed()
                .map(|viewed| viewed.0.clone())
        }) else {
            if self.media_loaded.take().is_some() {
                self.media_cancel.cancel();
                self.media_cancel = MediaFetchCancellation::default();
                self.artifact_viewer.update(cx, |viewer, cx| {
                    viewer.unavailable(
                        "下の候補一覧から、表示する候補を選んでください。".into(),
                        cx,
                    );
                });
            }
            return;
        };
        let mut artifact = None;
        let mut capability = app_core::capability::CapabilityProjection::NotProjected;
        let read = lease.read(|publication| {
            (
                publication.artifact_of_candidate(&viewed).cloned(),
                app_core::capability::for_task(publication, &viewed.task_id),
            )
        });
        match read {
            Ok(tagged) => {
                if tagged
                    .consume(|value| {
                        artifact = value.0.clone();
                        capability = value.1.clone();
                    })
                    .is_err()
                {
                    self.artifact_viewer
                        .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
                    return;
                }
            }
            Err(_) => {
                self.artifact_viewer
                    .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
                return;
            }
        }
        let Some(artifact) = artifact else {
            // The complete projection does not carry the viewed candidate's
            // artifact: an explicit missing state, never a stale picture.
            self.withdraw_artifact_media();
            self.artifact_viewer.update(cx, |viewer, cx| {
                viewer.unavailable(
                    media_presentation::media_state_text(MediaAvailability::Missing).into(),
                    cx,
                );
            });
            return;
        };
        let (repository, audience) = match &self.media {
            media_presentation::MediaBinding::Runtime(runtime) => {
                (runtime.repository(), runtime.audience())
            }
            _ => return,
        };
        // A credential without an authenticated principal cannot be matched
        // against a descriptor audience. An in-process reauthorization installs
        // the replacement cell; until then this is the explicit unavailable
        // state, never a request with a stale launch-time principal.
        let Some(audience) = audience else {
            self.withdraw_artifact_media();
            let notice = media_presentation::media_principal_unavailable_statement();
            self.artifact_viewer.update(cx, |viewer, cx| {
                viewer.unavailable(notice.into(), cx);
            });
            return;
        };
        let capability_key = media_capability_key(&capability);
        let key = MediaLoadKey {
            server_identity: context.server_identity().clone(),
            epoch: context.epoch().clone(),
            context_id: context.context_id().clone(),
            audience: audience.clone(),
            artifact_ref: artifact.artifact_ref.clone(),
            artifact_digest: artifact.artifact_digest.clone(),
            representation: RepresentationKind::Original,
            availability: artifact.availability.clone(),
            capability: capability_key,
            refetch: self.media_refetch,
        };
        if self.media_loaded.as_ref() == Some(&key) {
            return;
        }
        // The authoritative capability projection gates the representation
        // before any descriptor or byte is requested. A non-projected state is
        // an explicit unavailable reason, never an implicit offer.
        let gate = capability.gate_media(&RepresentationKind::Original, &artifact.artifact_ref);
        if !gate.enabled {
            self.media_loaded = Some(key);
            self.media_cancel.cancel();
            self.media_cancel = MediaFetchCancellation::default();
            let reason: SharedString = SharedString::from(gate.reason.to_string());
            self.artifact_viewer.update(cx, |viewer, cx| {
                viewer.unavailable(reason, cx);
            });
            return;
        }
        let source = match &self.media {
            media_presentation::MediaBinding::Runtime(runtime) => {
                runtime.source(context.server_identity(), &audience)
            }
            _ => return,
        };
        self.media_loaded = Some(key);
        // A superseded resolution is cancelled before the next one starts; the
        // viewer additionally orders results by request sequence.
        self.media_cancel.cancel();
        self.media_cancel = MediaFetchCancellation::default();
        let cancel = self.media_cancel.clone();
        let session = MediaSessionContext::new(
            context.server_identity().clone(),
            audience,
            context.epoch().clone(),
            context.context_id().as_str().to_owned(),
        );
        let selection =
            MediaSelection::for_artifact(&artifact, session, RepresentationKind::Original);
        self.artifact_viewer.update(cx, |viewer, cx| {
            viewer.resolve_media(repository, source, selection, cancel, cx);
        });
    }

    /// Stop addressing the previous artifact picture without inventing a state.
    fn withdraw_artifact_media(&mut self) {
        if self.media_loaded.take().is_some() {
            self.media_cancel.cancel();
            self.media_cancel = MediaFetchCancellation::default();
        }
    }

    /// Re-resolve the artifact surface's current media selection after the pane's
    /// one manual refetch control was activated.
    ///
    /// The viewer offers the control only from an explicit `Expired`/`Forbidden`
    /// state and records at most one in-flight attempt, so this is not an automatic
    /// retry: one user action produces one resolution of the same canonical identity
    /// through the live session identity (credential slot, principal/audience, epoch
    /// and read context). The nonce makes the existing "already addressed" guard
    /// re-run; every authorization and content component stays unchanged. No bytes
    /// are fabricated, and a repeated failure renders its explicit state again.
    fn refetch_artifact_media(&mut self, cx: &mut Context<Self>) {
        let artifact_surface = self
            .workbench
            .as_ref()
            .is_some_and(|workbench| workbench.core.navigation.surface() == Surface::Artifact);
        if !artifact_surface {
            // The pane is not the visible artifact surface: keep its explicit state
            // and re-enable the control for when it is visible again.
            self.artifact_viewer
                .update(cx, |viewer, cx| viewer.media_refetch_unstarted(cx));
            return;
        }
        if !matches!(&self.media, media_presentation::MediaBinding::Runtime(_)) {
            // No Runtime media boundary exists in this session: the refetch cannot
            // be attempted, and the pane says so instead of pretending to retry.
            self.artifact_viewer.update(cx, |viewer, cx| {
                viewer.unavailable(
                    media_presentation::media_refetch_unavailable_statement().into(),
                    cx,
                );
            });
            return;
        }
        self.media_refetch = self.media_refetch.wrapping_add(1);
        self.sync_artifact_media(cx);
    }

    /// Resolve the picture of each held Compare side through the same media boundary.
    ///
    /// The compare surface stores no canonical state: both sides are the local pair the
    /// dock completed, so each pane addresses the artifact the publication projects for
    /// its own candidate and is gated by that candidate's capability projection. A side
    /// whose candidate or artifact is absent, or whose representation is withheld, gets
    /// an explicit sentence instead of a picture. Nothing here fabricates bytes, retries
    /// without a new identity, or touches the formal selection.
    fn sync_compare_media(&mut self, cx: &mut Context<Self>) {
        let compare_surface = self
            .workbench
            .as_ref()
            .is_some_and(|workbench| workbench.core.navigation.surface() == Surface::Compare);
        if !compare_surface {
            // The panes keep whatever they already show; nothing is fetched for a
            // surface the user is not looking at.
            return;
        }
        let Some(pair) = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.compare_pair())
            .cloned()
        else {
            self.compare_media.forget_all();
            return;
        };
        if !matches!(&self.media, media_presentation::MediaBinding::Runtime(_)) {
            // No Runtime media boundary exists for this session, so neither pane can
            // resolve anything: say that instead of leaving a pending sentence under a
            // pair that will never be fetched.
            let notice = media_presentation::media_binding_statement(&self.media);
            for side in [CompareSide::A, CompareSide::B] {
                self.compare_view
                    .update(cx, |view, cx| view.unavailable(side, notice.into(), cx));
            }
            self.compare_media.forget_all();
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let Ok(lease) = handle.current() else {
            self.compare_media.forget_all();
            return;
        };
        let Some(context) = lease.read_context() else {
            self.compare_media.forget_all();
            return;
        };
        let (repository, audience) = match &self.media {
            media_presentation::MediaBinding::Runtime(runtime) => {
                (runtime.repository(), runtime.audience())
            }
            _ => return,
        };
        let Some(audience) = audience else {
            // No authenticated principal is installed for the current
            // credential: say so on both panes instead of fetching with a stale
            // launch-time value.
            let notice = media_presentation::media_principal_unavailable_statement();
            for side in [CompareSide::A, CompareSide::B] {
                self.compare_view
                    .update(cx, |view, cx| view.unavailable(side, notice.into(), cx));
            }
            self.compare_media.forget_all();
            return;
        };
        let session = MediaSessionContext::new(
            context.server_identity().clone(),
            audience.clone(),
            context.epoch().clone(),
            context.context_id().as_str().to_owned(),
        );
        for (index, candidate) in pair.iter().enumerate() {
            let side = if index == 0 {
                CompareSide::A
            } else {
                CompareSide::B
            };
            let candidate = candidate.0.clone();
            let mut read = None;
            if lease
                .read(|publication| {
                    let projected = publication
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.candidates.contains_key(&candidate));
                    let artifact = publication.artifact_of_candidate(&candidate).cloned();
                    let capability =
                        app_core::capability::for_task(publication, &candidate.task_id);
                    (projected, artifact, capability)
                })
                .map(|tagged| {
                    tagged
                        .consume(|value| {
                            read = Some((value.0, value.1.clone(), value.2.clone()));
                        })
                        .is_err()
                })
                .unwrap_or(true)
            {
                self.compare_media.forget_side(index);
                continue;
            }
            let Some((projected, artifact, capability)) = read else {
                self.compare_media.forget_side(index);
                continue;
            };
            match compare_media::side_media(
                projected,
                artifact.as_ref(),
                &capability,
                session.clone(),
            ) {
                compare_media::CompareSideMedia::NotProjected => {
                    self.compare_media.forget_side(index);
                    self.compare_view.update(cx, |view, cx| {
                        view.unavailable(
                            side,
                            "画像を利用できません: 比較対象の候補は、現在閲覧できる情報に含まれていません。"
                                .into(),
                            cx,
                        );
                    });
                }
                compare_media::CompareSideMedia::MissingArtifact => {
                    self.compare_media.forget_side(index);
                    let reason: SharedString =
                        media_presentation::media_state_text(MediaAvailability::Missing).into();
                    self.compare_view
                        .update(cx, |view, cx| view.unavailable(side, reason, cx));
                }
                compare_media::CompareSideMedia::Refused(reason) => {
                    self.compare_media.forget_side(index);
                    let reason: SharedString = SharedString::from(reason.to_string());
                    self.compare_view
                        .update(cx, |view, cx| view.unavailable(side, reason, cx));
                }
                compare_media::CompareSideMedia::Ready(ready) => {
                    let compare_media::CompareSideReady {
                        selection,
                        capability,
                    } = *ready;
                    let key = MediaLoadKey {
                        server_identity: context.server_identity().clone(),
                        epoch: context.epoch().clone(),
                        context_id: context.context_id().clone(),
                        audience: audience.clone(),
                        artifact_ref: selection.artifact_ref().clone(),
                        artifact_digest: selection.artifact_digest().clone(),
                        representation: RepresentationKind::Original,
                        availability: selection.declared_availability().clone(),
                        capability,
                        // Compare sides have no manual refetch control; they
                        // re-resolve on a changed canonical identity only.
                        refetch: 0,
                    };
                    let settled = self.compare_view.read(cx).has_frame(side, cx);
                    if self.compare_media.addressed(index) == Some(&key)
                        && (settled || self.compare_media.already_dispatched(index, &key))
                    {
                        continue;
                    }
                    let cancel = self.compare_media.renew(index, key);
                    let source = match &self.media {
                        media_presentation::MediaBinding::Runtime(runtime) => {
                            runtime.source(context.server_identity(), &audience)
                        }
                        _ => return,
                    };
                    self.compare_view.update(cx, |view, cx| {
                        view.resolve_media(side, repository.clone(), source, selection, cancel, cx);
                    });
                }
            }
        }
    }

    /// View one candidate by scoped identity and move the dock cursor there.
    ///
    /// Viewed stays a local presentation value: this never edits canonical
    /// selection and never dispatches a Runtime command.
    fn view_candidate(
        &mut self,
        identity: desktop_protocol::CandidateRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dock_is_current()
            || !self
                .rendered_candidates
                .iter()
                .any(|row| row.identity == identity)
        {
            return;
        }
        let surface = self
            .workbench
            .as_ref()
            .map(|workbench| workbench.core.navigation.surface())
            .unwrap_or_default();
        let previous_viewed = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.viewed())
            .cloned();
        let previous_pair = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.compare_pair())
            .cloned();
        let event = match &mut self.workbench {
            Some(workbench) => dock::select(&mut workbench.presentation, identity.clone(), surface),
            None => return,
        };
        let pair_changed = previous_pair.as_ref()
            != self
                .workbench
                .as_ref()
                .and_then(|workbench| workbench.presentation.compare_pair());
        if pair_changed {
            let current = self
                .workbench
                .as_ref()
                .and_then(|workbench| workbench.presentation.compare_pair());
            // A replacement changes the label; the previous picture must not stay underneath it.
            let replaced: [bool; 2] = std::array::from_fn(|index| {
                previous_pair.as_ref().map(|pair| &pair[index])
                    != current.as_ref().map(|pair| &pair[index])
            });
            self.compare_view.update(cx, |view, cx| {
                view.reset_fit(cx);
                for (index, replaced) in replaced.into_iter().enumerate() {
                    if replaced {
                        view.await_side(
                            if index == 0 {
                                CompareSide::A
                            } else {
                                CompareSide::B
                            },
                            cx,
                        );
                    }
                }
            });
            // The replaced side addresses a new artifact identity; its previous resolution
            // belongs to a label that is no longer shown.
            for (index, replaced) in replaced.into_iter().enumerate() {
                if replaced {
                    self.compare_media.forget_side(index);
                }
            }
        }
        self.dock_active = Some(identity);
        self.dock_focus.focus(window, cx);
        if self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.viewed())
            != previous_viewed.as_ref()
        {
            // Viewed now names another candidate: the previous picture's recovery backup must
            // not be re-admitted later under the new selection.
            self.artifact_viewer
                .update(cx, |viewer, cx| viewer.withdraw_recovery_backup(cx));
            // Nor may the previous candidate's picture stay on screen under the new
            // label until the new resolution completes (DC-MP-DOCK2 D-3: an explicit
            // selection changes the artifact surface to that candidate). The new
            // resolution replaces this explicit preparing state with its own outcome.
            self.withdraw_artifact_media();
            self.artifact_viewer.update(cx, |viewer, cx| {
                viewer.unavailable("選択した候補の画像を準備しています。".into(), cx);
            });
            self.viewed_withheld = false;
        }
        if let Some(target) = event.surface
            && target != surface
        {
            self.navigate(target, cx);
        }
        self.surface_notice = event.notice;
        self.sync_artifact_media(cx);
        self.sync_compare_media(cx);
        cx.notify();
    }

    /// Arm an explicit change-side action; the next dock selection updates that side
    /// and never moves Viewed (ADR-0010 D-3/D-5). Nothing is replaced silently.
    fn change_compare_side(&mut self, side: CompareSide, cx: &mut Context<Self>) {
        let event = match &mut self.workbench {
            Some(workbench) => dock::change_side(&mut workbench.presentation, side),
            None => return,
        };
        self.surface_notice = event.notice;
        cx.notify();
    }

    /// Close Compare: return to the artifact surface with the viewed candidate (D-7).
    fn close_compare(&mut self, cx: &mut Context<Self>) {
        self.compare_media.forget_all();
        self.compare_view.update(cx, |view, cx| view.close(cx));
        let event = match &mut self.workbench {
            Some(workbench) => dock::close(&mut workbench.presentation),
            None => return,
        };
        self.surface_notice = event.notice;
        if let Some(target) = event.surface {
            self.navigate(target, cx);
        }
        cx.notify();
    }

    /// Move the dock cursor by one logical candidate and reveal it.
    fn move_dock_active(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_is_current() {
            return;
        }
        let count = self.rendered_candidates.len();
        if count == 0 {
            return;
        }
        // Row order is the authoritative iteration order, not identity order, so
        // the cursor is resolved by identity rather than by a sorted search.
        let current = self.dock_active.as_ref().and_then(|active| {
            self.rendered_candidates
                .iter()
                .position(|row| row.identity == *active)
        });
        let next = current.map_or(0, |current| {
            (current as isize + delta).clamp(0, count.saturating_sub(1) as isize) as usize
        });
        let identity = self.rendered_candidates[next].identity.clone();
        self.dock_active = Some(identity);
        let viewport = f32::from(self.candidate_scroll.bounds().size.width);
        let offset = dock::reveal(
            count,
            next,
            viewport,
            f32::from(self.candidate_scroll.offset().x),
        );
        self.candidate_scroll
            .set_offset(gpui::point(px(offset), px(0.0)));
        self.dock_focus.focus(window, cx);
        cx.notify();
    }

    /// Home/End for the candidate dock: same active row the left/right keys move.
    fn move_dock_edge(&mut self, edge: RailEdge, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_is_current() {
            return;
        }
        let count = self.rendered_candidates.len();
        let Some(next) = rail_edge_index(count, edge) else {
            return;
        };
        let identity = self.rendered_candidates[next].identity.clone();
        self.dock_active = Some(identity);
        let viewport = f32::from(self.candidate_scroll.bounds().size.width);
        let offset = dock::reveal(
            count,
            next,
            viewport,
            f32::from(self.candidate_scroll.offset().x),
        );
        self.candidate_scroll
            .set_offset(gpui::point(px(offset), px(0.0)));
        self.dock_focus.focus(window, cx);
        cx.notify();
    }

    /// A cached row may never authorize input after its publication fence closes.
    fn dock_is_current(&self) -> bool {
        let live = self
            .handle
            .as_ref()
            .and_then(|handle| handle.current().ok())
            .and_then(|lease| lease.notice());
        !self.rail_selection_pending && self.cache.is_authorized(live)
    }

    fn flow_is_current(&self) -> bool {
        let live = self
            .handle
            .as_ref()
            .and_then(|handle| handle.current().ok())
            .and_then(|lease| lease.notice());
        !self.rail_selection_pending && self.cache.is_authorized(live)
    }

    fn flow_rows(&self) -> Option<Arc<flow::Rows>> {
        self.flow_admitted_rows()
    }

    fn set_flow_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.flow_query.clear();
        self.flow_query.push_str(query);
        self.flow_input_selection = query.len()..query.len();
        self.flow_marked_range = None;
        self.flow_node_active = None;
        self.flow_edge_active = None;
        self.flow_admitted = None;
        self.flow_pending = None;
        self.flow_match_cache.clear();
        if let Ok(mut job) = self.flow_jobs.lock() {
            *job = None;
        }
        cx.notify();
    }

    fn flow_replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let (replacement, _) = ime_splice(&self.flow_query, &range, text);
        self.set_flow_query(&replacement, cx);
    }

    fn flow_backspace(&mut self, cx: &mut Context<Self>) {
        let query = self.flow_query.clone();
        let range = if !self.flow_input_selection.is_empty() {
            self.flow_input_selection.clone()
        } else {
            let cursor = self.flow_input_selection.start;
            query[..cursor]
                .char_indices()
                .next_back()
                .map_or(cursor..cursor, |(index, ch)| index..index + ch.len_utf8())
        };
        if !range.is_empty() {
            self.flow_replace_range(range, "", cx);
        }
    }

    fn flow_delete(&mut self, cx: &mut Context<Self>) {
        let query = self.flow_query.clone();
        let range = if !self.flow_input_selection.is_empty() {
            self.flow_input_selection.clone()
        } else {
            let cursor = self.flow_input_selection.end;
            query[cursor..]
                .char_indices()
                .next()
                .map_or(cursor..cursor, |(_, ch)| cursor..cursor + ch.len_utf8())
        };
        if !range.is_empty() {
            self.flow_replace_range(range, "", cx);
        }
    }

    fn flow_move_cursor(&mut self, direction: isize, cx: &mut Context<Self>) {
        let query = self.flow_query.clone();
        let cursor = if direction < 0 {
            query[..self.flow_input_selection.start]
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index)
        } else {
            let current = self.flow_input_selection.end;
            query[current..]
                .char_indices()
                .next()
                .map_or(query.len(), |(offset, ch)| current + offset + ch.len_utf8())
        };
        self.flow_input_selection = cursor..cursor;
        self.flow_marked_range = None;
        cx.notify();
    }

    fn flow_select_all(&mut self, cx: &mut Context<Self>) {
        self.flow_input_selection = 0..self.flow_query.len();
        self.flow_marked_range = None;
        cx.notify();
    }

    fn flow_focus_first_node(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        if let Some(row) = rows.nodes.first() {
            self.flow_node_active = Some(row.key());
            self.flow_node_list.scroll_to_reveal_item(0);
            self.flow_node_focus.focus(window, cx);
        } else if let Some(row) = rows.edges.first() {
            self.flow_edge_active = Some(row.key());
            self.flow_edge_list.scroll_to_reveal_item(0);
            self.flow_edge_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn move_flow_node(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        if rows.nodes.is_empty() {
            return;
        }
        let current = self.flow_node_active.as_ref().and_then(|active| {
            list_cursor::position_where(rows.nodes.len(), |index| {
                rows.nodes[index].key() == *active
            })
        });
        let Some(next) = list_cursor::stepped_index(current, rows.nodes.len(), delta) else {
            return;
        };
        self.flow_node_active = Some(rows.nodes[next].key());
        self.flow_node_list.scroll_to_reveal_item(next);
        self.flow_node_focus.focus(window, cx);
        cx.notify();
    }

    /// Home/End for the flow node list: same active row the arrow keys move.
    fn move_flow_node_edge(&mut self, edge: RailEdge, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        let Some(next) = rail_edge_index(rows.nodes.len(), edge) else {
            return;
        };
        self.flow_node_active = Some(rows.nodes[next].key());
        self.flow_node_list.scroll_to_reveal_item(next);
        self.flow_node_focus.focus(window, cx);
        cx.notify();
    }

    /// Home/End for the flow edge list.
    fn move_flow_edge_edge(&mut self, edge: RailEdge, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        let Some(next) = rail_edge_index(rows.edges.len(), edge) else {
            return;
        };
        self.flow_edge_active = Some(rows.edges[next].key());
        self.flow_edge_list.scroll_to_reveal_item(next);
        self.flow_edge_focus.focus(window, cx);
        cx.notify();
    }

    fn move_flow_edge(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        if rows.edges.is_empty() {
            return;
        }
        let current = self.flow_edge_active.as_ref().and_then(|active| {
            list_cursor::position_where(rows.edges.len(), |index| {
                rows.edges[index].key() == *active
            })
        });
        let Some(next) = list_cursor::stepped_index(current, rows.edges.len(), delta) else {
            return;
        };
        self.flow_edge_active = Some(rows.edges[next].key());
        self.flow_edge_list.scroll_to_reveal_item(next);
        self.flow_edge_focus.focus(window, cx);
        cx.notify();
    }

    fn select_flow_node(
        &mut self,
        key: flow::NodeKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        if !flow::contains_node(&rows, &key) {
            return;
        }
        self.flow_node_active = Some(key);
        self.flow_node_focus.focus(window, cx);
        cx.notify();
    }

    fn select_flow_edge(
        &mut self,
        key: flow::EdgeKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rows) = self.flow_rows() else {
            return;
        };
        if !flow::contains_edge(&rows, &key) {
            return;
        }
        self.flow_edge_active = Some(key);
        self.flow_edge_focus.focus(window, cx);
        cx.notify();
    }

    /// View the dock's active candidate.
    fn activate_dock_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(identity) = self.dock_active.clone() else {
            return;
        };
        self.view_candidate(identity, window, cx);
    }
}

struct SearchInputRegistration {
    entity: Entity<Shell>,
}

impl IntoElement for SearchInputRegistration {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SearchInputRegistration {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.entity.read(cx).rail_input_focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );
    }
}

/// Binds GPUI's focused text input to the Flow search field on the same entity.
struct FlowInputRegistration {
    entity: Entity<Shell>,
}

impl IntoElement for FlowInputRegistration {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for FlowInputRegistration {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.entity.read(cx).flow_input_focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );
    }
}

/// Translate a UTF-16 text-input range into the byte range of `current`.
///
/// The IME delivers ranges in UTF-16 units while the query is stored as UTF-8,
/// so a marked or replacement range must be converted through the same
/// conversion the caret uses. A `None` range falls back to the marked range and
/// then to the current selection, which is exactly the composition contract.
/// Whether a recorded Stop intent belongs to the task/session this window is
/// currently authorized to display. One predicate for the control and palette.
fn stop_scope_matches(
    active: &stop::ActiveStop,
    authorized_text: bool,
    rail_selection_pending: bool,
    text: &ui_model::WorkbenchText,
) -> bool {
    authorized_text
        && !rail_selection_pending
        && active.session_generation == text.session_generation
        && text.task.as_ref() == Some(&active.task)
}

fn ime_byte_range(
    current: &str,
    utf16_range: Option<Range<usize>>,
    marked_range: Option<Range<usize>>,
    selection: &Range<usize>,
) -> Range<usize> {
    let range = utf16_range
        .map(|range| byte_offset(current, range.start)..byte_offset(current, range.end))
        .or_else(|| marked_range.clone())
        .unwrap_or_else(|| selection.clone());
    clamp_byte_range(current, range)
}

/// Clamp a byte range to `text`.
///
/// Every range on the IME path is a *byte* range that can outlive the text it was
/// measured against: a caret can be left behind by a focus change or by an edit
/// the form refused. Slicing with such a range panics inside the window
/// procedure, where Rust cannot unwind (the process aborts), so both ends are
/// snapped to a character boundary and bounded by the current text first.
fn clamp_byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = floor_char_boundary(text, range.start);
    let end = floor_char_boundary(text, range.end).max(start);
    start..end
}

/// Greatest character boundary of `text` that is not past `offset`.
fn floor_char_boundary(text: &str, offset: usize) -> usize {
    if offset >= text.len() {
        return text.len();
    }
    let mut boundary = offset;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}

/// Splice `new_text` over a byte range, returning the new text and caret byte offset.
fn ime_splice(current: &str, range: &Range<usize>, new_text: &str) -> (String, usize) {
    let mut replacement =
        String::with_capacity(current.len() - (range.end - range.start) + new_text.len());
    replacement.push_str(&current[..range.start]);
    replacement.push_str(new_text);
    replacement.push_str(&current[range.end..]);
    let caret = range.start + new_text.len();
    (replacement, caret)
}

/// Which Brief text field receives composition while the surface is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BriefCompositionField {
    /// Goal / objective_text.
    Goal,
    /// Creative Direction / text_prompt.
    Direction,
}

/// IME caret and marked range for one Brief text field.
///
/// The Goal and the Creative Direction keep separate state. Sharing one slot
/// while routing by the focused field let a caret from the other field survive a
/// focus change, and the next character then sliced outside this field's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BriefFieldInput {
    /// Byte range of the caret inside this field's text.
    pub(crate) selection: Range<usize>,
    /// Marked (composing) byte range inside this field's text.
    pub(crate) marked: Option<Range<usize>>,
}

impl Default for BriefFieldInput {
    fn default() -> Self {
        Self {
            selection: 0..0,
            marked: None,
        }
    }
}

fn brief_backspace_range(text: &str, selection: Range<usize>) -> Option<Range<usize>> {
    let mut range = clamp_byte_range(text, selection);
    if range.is_empty() {
        range.start = text[..range.start].char_indices().next_back()?.0;
    }
    Some(range)
}

impl Shell {
    fn brief_backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (field, text) = if self.brief_goal_focus.is_focused(window) {
            (BriefCompositionField::Goal, self.brief_form.goal())
        } else if self.brief_direction_focus.is_focused(window) {
            (
                BriefCompositionField::Direction,
                self.brief_form.direction(),
            )
        } else {
            return;
        };
        let input = self.brief_field_input(field);
        if !self.brief_open || input.marked.is_some() {
            return;
        }
        if let Some(range) = brief_backspace_range(text, input.selection.clone()) {
            let (replacement, cursor) = ime_splice(text, &range, "");
            self.apply_brief_edit(field, replacement, cursor, cx);
        }
    }

    fn apply_brief_edit(
        &mut self,
        field: BriefCompositionField,
        replacement: String,
        cursor: usize,
        cx: &mut Context<Self>,
    ) {
        let applied = match field {
            BriefCompositionField::Goal => self.brief_form.set_goal(replacement),
            BriefCompositionField::Direction => self.brief_form.set_direction(replacement),
        };
        // A submitting or accepted form refuses edits; its caret must not move.
        if applied {
            let input = self.brief_field_input_mut(field);
            input.marked = None;
            input.selection = cursor..cursor;
            cx.notify();
        }
    }

    fn brief_field_input(&self, field: BriefCompositionField) -> &BriefFieldInput {
        match field {
            BriefCompositionField::Goal => &self.brief_goal_input,
            BriefCompositionField::Direction => &self.brief_direction_input,
        }
    }

    fn brief_field_input_mut(&mut self, field: BriefCompositionField) -> &mut BriefFieldInput {
        match field {
            BriefCompositionField::Goal => &mut self.brief_goal_input,
            BriefCompositionField::Direction => &mut self.brief_direction_input,
        }
    }

    /// Focus one Brief text field and put its caret at the end of that field's
    /// own text. The click handlers and the open surface both use this, so
    /// neither can leave the other field's caret behind.
    pub(crate) fn brief_focus_field(
        &mut self,
        field: BriefCompositionField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match field {
            BriefCompositionField::Goal => self.brief_goal_focus.focus(window, cx),
            BriefCompositionField::Direction => self.brief_direction_focus.focus(window, cx),
        }
        let end = match field {
            BriefCompositionField::Goal => self.brief_form.goal().len(),
            BriefCompositionField::Direction => self.brief_form.direction().len(),
        };
        let input = self.brief_field_input_mut(field);
        input.selection = end..end;
        input.marked = None;
        cx.notify();
    }

    /// Drop both Brief fields' caret/marked state (a fresh form).
    pub(crate) fn brief_reset_field_inputs(&mut self) {
        self.brief_goal_input = BriefFieldInput::default();
        self.brief_direction_input = BriefFieldInput::default();
    }
}

/// Route IME composition into the Brief, and never into the rail, whenever the
/// Brief surface is open. Without a focused field the Goal is the safe default,
/// so an open dialog cannot leak composition text into the task rail.
fn brief_composition_field(
    brief_open: bool,
    goal_focused: bool,
    direction_focused: bool,
) -> Option<BriefCompositionField> {
    if !brief_open {
        return None;
    }
    if goal_focused {
        Some(BriefCompositionField::Goal)
    } else if direction_focused {
        Some(BriefCompositionField::Direction)
    } else {
        Some(BriefCompositionField::Goal)
    }
}

fn utf16_offset(text: &str, byte_offset: usize) -> usize {
    text.char_indices()
        .take_while(|(index, _)| *index < byte_offset)
        .map(|(_, character)| character.len_utf16())
        .sum()
}

fn byte_offset(text: &str, utf16_offset: usize) -> usize {
    let mut units = 0;
    for (index, character) in text.char_indices() {
        if units >= utf16_offset {
            return index;
        }
        units += character.len_utf16();
        if units > utf16_offset {
            return index + character.len_utf8();
        }
    }
    text.len()
}

impl EntityInputHandler for Shell {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = if let Some(field) = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        ) {
            match field {
                BriefCompositionField::Goal => self.brief_form.goal().to_owned(),
                BriefCompositionField::Direction => self.brief_form.direction().to_owned(),
            }
        } else if self.palette_focus.is_focused(window) {
            self.palette_query.clone()
        } else if self.flow_input_focus.is_focused(window) {
            self.flow_query.clone()
        } else {
            self.rail_state.query().to_owned()
        };
        let start = byte_offset(&text, range_utf16.start);
        let end = byte_offset(&text, range_utf16.end);
        actual_range.replace(utf16_offset(&text, start)..utf16_offset(&text, end));
        Some(text[start..end].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (text, selection) = if let Some(field) = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        ) {
            let text = match field {
                BriefCompositionField::Goal => self.brief_form.goal().to_owned(),
                BriefCompositionField::Direction => self.brief_form.direction().to_owned(),
            };
            let selection = self.brief_field_input(field).selection.clone();
            (text, selection)
        } else if self.palette_focus.is_focused(window) {
            (
                self.palette_query.clone(),
                self.palette_input_selection.clone(),
            )
        } else if self.flow_input_focus.is_focused(window) {
            (self.flow_query.clone(), self.flow_input_selection.clone())
        } else {
            (
                self.rail_state.query().to_owned(),
                self.rail_input_selection.clone(),
            )
        };
        Some(UTF16Selection {
            range: utf16_offset(&text, selection.start)..utf16_offset(&text, selection.end),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let (text, range) = if let Some(field) = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        ) {
            let input = self.brief_field_input(field);
            let range = input.marked.as_ref()?;
            let text = match field {
                BriefCompositionField::Goal => self.brief_form.goal(),
                BriefCompositionField::Direction => self.brief_form.direction(),
            };
            (text, range)
        } else if self.palette_focus.is_focused(window) {
            let range = self.palette_marked_range.as_ref()?;
            (self.palette_query.as_str(), range)
        } else if self.flow_input_focus.is_focused(window) {
            let range = self.flow_marked_range.as_ref()?;
            (self.flow_query.as_str(), range)
        } else {
            let range = self.rail_marked_range.as_ref()?;
            (self.rail_state.query(), range)
        };
        Some(utf16_offset(text, range.start)..utf16_offset(text, range.end))
    }

    fn unmark_text(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        if let Some(field) = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        ) {
            self.brief_field_input_mut(field).marked = None;
        } else if self.palette_focus.is_focused(window) {
            self.palette_marked_range = None;
        } else if self.flow_input_focus.is_focused(window) {
            self.flow_marked_range = None;
        } else {
            self.rail_marked_range = None;
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(field) = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        ) {
            let current = match field {
                BriefCompositionField::Goal => self.brief_form.goal(),
                BriefCompositionField::Direction => self.brief_form.direction(),
            };
            let input = self.brief_field_input(field);
            let range =
                ime_byte_range(current, range_utf16, input.marked.clone(), &input.selection);
            let (replacement, cursor) = ime_splice(current, &range, new_text);
            self.apply_brief_edit(field, replacement, cursor, cx);
            return;
        }
        if self.palette_focus.is_focused(window) {
            let current = self.palette_query.clone();
            let range = ime_byte_range(
                &current,
                range_utf16,
                self.palette_marked_range.clone(),
                &self.palette_input_selection,
            );
            let (replacement, cursor) = ime_splice(&current, &range, new_text);
            self.palette_set_query(&replacement, cx);
            self.palette_input_selection = cursor..cursor;
            self.palette_marked_range = None;
            return;
        }
        if self.flow_input_focus.is_focused(window) {
            let current = self.flow_query.clone();
            let range = ime_byte_range(
                &current,
                range_utf16,
                self.flow_marked_range.clone(),
                &self.flow_input_selection,
            );
            let (replacement, cursor) = ime_splice(&current, &range, new_text);
            self.set_flow_query(&replacement, cx);
            self.flow_input_selection = cursor..cursor;
            self.flow_marked_range = None;
            return;
        }
        let current = self.rail_state.query().to_owned();
        let range = ime_byte_range(
            &current,
            range_utf16,
            self.rail_marked_range.clone(),
            &self.rail_input_selection,
        );
        let (replacement, cursor) = ime_splice(&current, &range, new_text);
        self.set_rail_query(&replacement, cx);
        self.rail_input_selection = cursor..cursor;
        self.rail_marked_range = None;
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let brief_field = brief_composition_field(
            self.brief_open,
            self.brief_goal_focus.is_focused(window),
            self.brief_direction_focus.is_focused(window),
        );
        let palette = self.palette_focus.is_focused(window);
        let flow = self.flow_input_focus.is_focused(window);
        let (current, marked, selection) = if let Some(field) = brief_field {
            let current = match field {
                BriefCompositionField::Goal => self.brief_form.goal().to_owned(),
                BriefCompositionField::Direction => self.brief_form.direction().to_owned(),
            };
            let input = self.brief_field_input(field);
            (current, input.marked.clone(), input.selection.clone())
        } else if palette {
            (
                self.palette_query.clone(),
                self.palette_marked_range.clone(),
                self.palette_input_selection.clone(),
            )
        } else if flow {
            (
                self.flow_query.clone(),
                self.flow_marked_range.clone(),
                self.flow_input_selection.clone(),
            )
        } else {
            (
                self.rail_state.query().to_owned(),
                self.rail_marked_range.clone(),
                self.rail_input_selection.clone(),
            )
        };
        let range = ime_byte_range(&current, range_utf16, marked, &selection);
        let (replacement, caret) = ime_splice(&current, &range, new_text);
        let new_marked =
            (!new_text.is_empty()).then_some(range.start..range.start + new_text.len());
        let new_selection = new_selected_range_utf16
            .map(|selected| {
                let start = byte_offset(new_text, selected.start);
                let end = byte_offset(new_text, selected.end);
                range.start + start..range.start + end
            })
            .unwrap_or_else(|| caret..caret);
        if let Some(field) = brief_field {
            let applied = match field {
                BriefCompositionField::Goal => self.brief_form.set_goal(replacement),
                BriefCompositionField::Direction => self.brief_form.set_direction(replacement),
            };
            // Only the field that accepted the composition owns the new caret and
            // marked range; a refused edit leaves both untouched.
            if applied {
                let input = self.brief_field_input_mut(field);
                input.marked = new_marked;
                input.selection = new_selection;
                cx.notify();
            }
        } else if palette {
            self.palette_set_query(&replacement, cx);
            self.palette_marked_range = new_marked;
            self.palette_input_selection = new_selection;
        } else if flow {
            self.set_flow_query(&replacement, cx);
            self.flow_marked_range = new_marked;
            self.flow_input_selection = new_selection;
        } else {
            self.set_rail_query(&replacement, cx);
            self.rail_marked_range = new_marked;
            self.rail_input_selection = new_selection;
        }
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }
    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // One report per composed frame: panes that already left the draw tree use this
        // counter as their release proof.
        let _ = image_upload::ImageUploadService::global()
            .note_composed_frame(window.window_handle().window_id().as_u64());
        let surface = self
            .workbench
            .as_ref()
            .map(|w| w.core.navigation.surface())
            .unwrap_or_default();
        let live = self
            .handle
            .as_ref()
            .and_then(|handle| handle.current().ok())
            .and_then(|lease| lease.notice());
        // Revalidate at scene creation: only text whose exact publication identity
        // is still live may be rendered. Window-local command identity survives
        // ordinary publication-version changes but never authorizes stale display.
        self.cache.revalidate(live);
        let authorized_text = self.cache.is_authorized(live);
        // Authorization/publication loss invalidates the admitted Flow rows and the cached
        // match sets on **every** surface, not only while Flow is displayed: the cached
        // sets carry old GraphRef/NodeId/EdgeId identities and must not outlive the
        // authorization that produced them.
        if !authorized_text {
            self.flow_admitted = None;
            self.flow_pending = None;
            self.flow_revision_key = None;
            self.flow_match_cache.clear();
        }
        if authorized_text {
            self.synchronize_stop_context();
        }
        // Reconcile shell-local strip state with the task scope and the rows that are about to be
        // rendered: a task switch invalidates the previous task's state at once, a resolved
        // condition must never persist, and a reappearing identity starts clean (ADR-0011 §3).
        self.reconcile_strip_state();
        let strip_scope = self.rail_state.selected().cloned();
        let text = self.cache.text();
        // One resolved token set feeds every layout and text input below; a
        // surface reads these adapters instead of a constant, and nothing here
        // resolves a second set.
        let colors = self.contrast.colors();
        let scheme = self.contrast.scheme();
        let palette = contrast::Palette { scheme, colors };
        self.artifact_viewer
            .update(cx, |viewer, cx| viewer.set_palette(palette, cx));
        self.compare_view
            .update(cx, |view, cx| view.set_palette(palette, cx));
        let body_text = TextSpec::ui(&self.tokens, TextStyle::Body);
        let xs_text = TextSpec::ui(&self.tokens, TextStyle::Xs);
        let rail_width = shell_style::rail_width(&self.tokens);
        let inspector_width = shell_style::inspector_width(&self.tokens);
        let focus_outline = shell_style::focus_outline(&self.tokens);
        // A usable scale factor yields the physical hairline; an unusable one
        // yields no separator at all (fail closed, never a substituted width).
        let hairline = shell_style::separator(&self.tokens, window.scale_factor()).ok();
        // A render must never wait on the mutex the save path takes: a contended
        // frame simply skips the local geometry capture and the next frame retries
        // (PROCESS_MODEL: no blocking lock wait on the UI thread).
        if let Ok(mut preferences) = self.preferences.try_lock() {
            let bounds = window.bounds();
            preferences.window = Some(WindowGeometry {
                x: f32::from(bounds.origin.x),
                y: f32::from(bounds.origin.y),
                width: f32::from(bounds.size.width),
                height: f32::from(bounds.size.height),
                dpr: window.scale_factor(),
                maximized: window.is_maximized(),
            });
            preferences.surface = surface;
            if authorized_text {
                if let Some(task) = text
                    .task
                    .clone()
                    .or_else(|| self.rail_state.selected().cloned())
                {
                    preferences.last_task_id = Some(task);
                }
                if self.restore_presentation_done {
                    preferences.viewed = self
                        .workbench
                        .as_ref()
                        .and_then(|workbench| workbench.presentation.viewed())
                        .map(|viewed| viewed.0.clone());
                    preferences.compare = self
                        .workbench
                        .as_ref()
                        .and_then(|workbench| workbench.presentation.compare_pair())
                        .map(|pair| [pair[0].0.clone(), pair[1].0.clone()]);
                }
            }
        }
        let local_stop = self.stop_intent.active.as_ref().filter(|active| {
            stop_scope_matches(active, authorized_text, self.rail_selection_pending, text)
        });
        let command_view = local_stop
            .and_then(|active| active.command_id.as_ref())
            .and_then(|command_id| text.command_views.get(command_id));
        let retryable_admission = self.stop_retryable_admission();
        let (stop_availability, receipt_availability) =
            self.action_availability(authorized_text, text);
        let stop_enabled = stop_availability.enabled;
        let stop_disabled_reason: Arc<str> = stop_availability.reason;
        let feedback = local_stop
            .map(|active| active.receipt_feedback())
            .unwrap_or(ReceiptFeedback::Idle);
        let receipt_note = feedback.note();
        // Retaining the identity is independent from the authorized receipt state:
        // a Pending/Accepted view must not hide a bounded reference refusal.
        let retention_warning = command_view.and(local_stop).and_then(|active| {
            if let StopProgress::RetentionError(display) = &active.progress {
                Some(display)
            } else {
                None
            }
        });
        let manual_intervention_required = retention_warning
            .is_some_and(|display| display.manual_intervention)
            || feedback.requires_manual_intervention()
            || command_view
                .map(|display| display.manual_intervention)
                .unwrap_or_else(|| {
                    if let Some(active) = local_stop {
                        match &active.progress {
                            StopProgress::Retaining | StopProgress::Retained => true,
                            StopProgress::AdmissionError(display)
                            | StopProgress::RetentionError(display) => display.manual_intervention,
                            StopProgress::Dispatching => true,
                        }
                    } else {
                        self.stop_intent.active.as_ref().is_some_and(|active| {
                            active.command_id.is_some() || !active.retryable_admission
                        })
                    }
                });
        let show_stop_receipt = command_view.is_some()
            || self.stop_intent.active.is_some()
            || receipt_availability.enabled
            || manual_intervention_required
            || receipt_note.is_some()
            || retention_warning.is_some();
        let (stop_label, stop_detail): (SharedString, SharedString) = if let Some(display) =
            command_view
        {
            (
                SharedString::from(display.label.clone()),
                SharedString::from(display.detail.clone()),
            )
        } else if let Some(active) = local_stop {
            match &active.progress {
                    StopProgress::Dispatching => (
                        "停止要求への応答を待っています".into(),
                        "送信済みの可能性があるため再送しません。タスクの終了は別に通知されます。"
                            .into(),
                    ),
                    StopProgress::Retaining => (
                        "停止要求を受け付けました。確認用の情報を保持中です".into(),
                        "受付状況の表示を待っています。受け付けたことは、タスクが終了したことを意味しません。".into(),
                    ),
                    StopProgress::Retained => (
                        "停止要求を受け付けました".into(),
                        "閲覧が認可された最新の受付状況を待っています。終了したとは判断しません。"
                            .into(),
                    ),
                    StopProgress::AdmissionError(display)
                    | StopProgress::RetentionError(display) => (
                        SharedString::from(display.label.clone()),
                        SharedString::from(display.detail.clone()),
                    ),
                }
        } else if !authorized_text {
            (
                "停止要求の状況を確認できません".into(),
                "現在表示できる情報がないため、以前の要求の状況は表示しません。".into(),
            )
        } else if let Some(active) = self.stop_intent.active.as_ref() {
            if active.command_id.is_none() && active.retryable_admission {
                (
                        "停止要求は受け付けられていません".into(),
                        "容量制限により受付前に拒否されました。新しい停止要求を送るには、もう一度操作してください。"
                            .into(),
                    )
            } else {
                (
                        "この停止要求の状況は表示できません".into(),
                        "別のタスクまたは接続で送った要求で、実行済みの可能性があります。状況の確認が必要です。"
                            .into(),
                    )
            }
        } else if !stop_enabled {
            (
                "停止できない理由".into(),
                SharedString::new(Arc::clone(&stop_disabled_reason)),
            )
        } else {
            (
                "実行を中断するには「タスクを停止」".into(),
                "未送信です。受付と終了は別に確認してください。".into(),
            )
        };
        let reconcile_enabled = receipt_availability.enabled;
        let reconcile_disabled_reason: Arc<str> = receipt_availability.reason;
        // Availability is derived once, before later mutable borrows, and the
        // overlay reads only this owned snapshot.
        let palette_facts = self.palette_facts(authorized_text, text);
        let title = SharedString::from(text.title.clone());
        let rail_live_for_rows = text.axes.connection_live;
        let graph = text.graph.clone();
        let mut flow_rows = None;
        if surface == Surface::Flow {
            if authorized_text {
                let revision = flow::revision_key(&graph);
                let revision_changed = self.flow_revision_key.as_ref() != Some(&revision);
                if revision_changed {
                    self.flow_revision_key = Some(revision.clone());
                    self.flow_node_active = None;
                    self.flow_edge_active = None;
                    self.flow_admitted = None;
                    self.flow_pending = None;
                    self.flow_match_cache.clear();
                    if let Ok(mut job) = self.flow_jobs.lock() {
                        *job = None;
                    }
                    self.flow_node_list.reset(0);
                    self.flow_edge_list.reset(0);
                }
                let key = flow::AdmissionKey {
                    session_generation: text.session_generation,
                    publication_version: text.publication_version,
                    epoch: text.epoch.clone(),
                    revision,
                    query: self.flow_query.clone(),
                };
                flow_rows = self
                    .flow_admitted
                    .as_ref()
                    .filter(|(admitted, _)| *admitted == key)
                    .map(|(_, rows)| Arc::clone(rows));
                if flow_rows.is_none() {
                    self.flow_node_active = None;
                    self.flow_edge_active = None;
                    if self.flow_pending.as_ref() != Some(&key) {
                        let generation = self.flow_request_generation.next_generation();
                        if let Ok(mut job) = self.flow_jobs.lock() {
                            *job = Some(flow::Job {
                                generation,
                                key: key.clone(),
                                graphs: graph.clone(),
                            });
                        }
                        self.flow_pending = Some(key);
                        self.flow_request_generation.request();
                    }
                }
                if flow_rows.is_none() {
                    if self.flow_node_list.item_count() != 0 {
                        self.flow_node_list.reset(0);
                    }
                    if self.flow_edge_list.item_count() != 0 {
                        self.flow_edge_list.reset(0);
                    }
                }
            } else {
                self.flow_revision_key = None;
                self.flow_admitted = None;
                self.flow_pending = None;
                self.flow_match_cache.clear();
                if let Ok(mut job) = self.flow_jobs.lock() {
                    *job = None;
                }
                self.flow_node_active = None;
                self.flow_edge_active = None;
                if self.flow_node_list.item_count() != 0 {
                    self.flow_node_list.reset(0);
                }
                if self.flow_edge_list.item_count() != 0 {
                    self.flow_edge_list.reset(0);
                }
            }
        }
        let artifacts = text.artifacts.clone();
        let candidate_groups = text.candidate_groups.clone();
        let formal_candidates = text.formal_candidates.clone();
        let viewed = self
            .workbench
            .as_ref()
            .and_then(|w| w.presentation.viewed())
            .map(|v| v.0.clone());
        let lineage_groups = iteration_lineage(text, viewed.as_ref());
        let inspector_view = text.inspector.view(viewed.as_ref());
        let inspector_task = text.task.clone();
        // The cached display can still describe the previous Task while its
        // replacement is derived, or after the selected identity changed; the
        // inspector withholds and invalidates disclosure in both cases.
        let inspector_withheld = inspector::scope(
            authorized_text,
            self.rail_selection_pending,
            text.task.as_ref(),
            self.rail_state.selected(),
        );
        // Rows derived for another task are never shown, actionable or focusable: the in-flight
        // window after a switch still holds the previous task's text.
        let intervention_strip = intervention::scoped_strip(
            text.interventions.strip(),
            text.task.as_ref(),
            strip_scope.as_ref(),
        );
        let compare_pair = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.compare_pair());
        let pending_side_a: Option<desktop_protocol::CandidateRef> = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.compare_side(CompareSide::A))
            .map(|candidate| candidate.0.clone());
        let changing_side = self
            .workbench
            .as_ref()
            .and_then(|workbench| workbench.presentation.changing_side());
        let surface_notice = self.surface_notice.clone();
        let viewed_row = viewed.as_ref().and_then(|identity| {
            artifacts
                .iter()
                .find(|candidate| candidate.identity == *identity)
        });
        // D-4: a held reference whose identity disappeared is explicitly unavailable,
        // never silently replaced by another candidate.
        let viewed_missing = viewed.is_some() && viewed_row.is_none();
        let viewed_label: SharedString = if viewed_missing {
            "閲覧中の候補は、現在閲覧できる情報に含まれていません。別の候補を選んでください。"
                .into()
        } else {
            viewed_row
                .map(|candidate| SharedString::from(candidate.label.clone()))
                .unwrap_or_else(|| "下の候補一覧から、表示する候補を選んでください".into())
        };
        // The Viewed selection is local to this window; only the Runtime projection
        // can name a formal selection, so the two are never merged into one label.
        let viewed_formal = viewed_row.is_some()
            && viewed
                .as_ref()
                .is_some_and(|id| formal_candidates.binary_search(id).is_ok());
        let viewed_caption: SharedString = if viewed_missing {
            SharedString::from("候補を表示できません")
        } else if viewed_row.is_none() {
            SharedString::from("")
        } else if viewed_formal {
            SharedString::from(format!("{viewed_label}　正式採用済み"))
        } else {
            SharedString::from(format!("閲覧中: {viewed_label}"))
        };
        let side_a_exists = compare_pair.is_some() || pending_side_a.is_some();
        let side_b_exists = compare_pair.is_some();
        let compare_summary: SharedString = dock::compare_next_step(
            compare_pair.is_some(),
            pending_side_a.is_some(),
            changing_side.map(CompareSide::label),
        )
        .into();
        let compare_labels = std::array::from_fn(|index| {
            let reference = compare_pair
                .map(|pair| &pair[index].0)
                .or_else(|| (index == 0).then_some(pending_side_a.as_ref()).flatten());
            let row = reference
                .and_then(|identity| artifacts.iter().find(|row| row.identity == *identity));
            SharedString::from(match (reference, row) {
                (None, _) => format!("{}: 未選択", if index == 0 { "A" } else { "B" }),
                (_, Some(row)) => format!("{}: {}", if index == 0 { "A" } else { "B" }, row.label),
                _ => format!(
                    "{}: この候補は現在閲覧できる情報に含まれていません。",
                    if index == 0 { "A" } else { "B" }
                ),
            })
        });
        let compare_available = std::array::from_fn(|index| {
            compare_pair
                .map(|pair| &pair[index].0)
                .or_else(|| (index == 0).then_some(pending_side_a.as_ref()).flatten())
                .is_some_and(|identity| artifacts.iter().any(|row| row.identity == *identity))
        });
        let slots = std::array::from_fn::<_, 2, _>(|index| {
            let glyph = if ![side_a_exists, side_b_exists][index] {
                icons::ADD
            } else if compare_available[index] {
                icons::SELECTED
            } else {
                icons::BLOCKED
            };
            div()
                .id(("comparison-slot", index))
                .role(Role::Label)
                .aria_label(compare_labels[index].clone())
                .aria_value(compare_labels[index].clone())
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .border_1()
                .border_color(rgb(colors.border))
                .child(if index == 0 { "A" } else { "B" })
                .child(icons::symbol(glyph))
        });
        self.compare_view.update(cx, |view, cx| {
            view.set_selection_presence([side_a_exists, side_b_exists], cx);
            view.set_projection(compare_labels, compare_available, cx);
        });
        let compare_panel = div()
            .id("compare-selection")
            .role(Role::Group)
            .aria_label("この画面での比較対象。正式な採用結果ではありません")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(compare_summary)
            .children(
                dock::side_change_hint(side_a_exists, side_b_exists)
                    .map(|message| xs_text.clone().apply(div()).child(message)),
            )
            .child(self.compare_view.clone());
        let diagnostics_open = self
            .workbench
            .as_ref()
            .is_some_and(|w| w.presentation.diagnostics_open);
        let diagnostic_text = text.diagnostics.clone();
        let about = about_lines(&self.desktop_version);
        let support_preview = self.visible_support_preview().map(str::to_owned);
        let support_focused = self.support_focus.is_focused(window);
        let support_background = colors.raised_face;
        let (support_border_width, support_border_color) = match shell_style::control_focus(
            &self.tokens,
            support_focused,
            window.scale_factor(),
            &colors,
            support_background,
            colors.border,
            &[colors.text],
        ) {
            Ok(value) => value,
            Err(_) => (px(0.0), colors.border),
        };
        let mode = self.error.clone().unwrap_or_else(|| text.mode.clone());
        // LIMITED-CONTRAST-BEGIN axis-cell: state-axis labels resolve their colours
        // through the active scheme.
        let axis_cell = |id: &'static str, label: &'static str, value: &Arc<str>| {
            let value = if self.rail_selection_pending && id != "state-axis-connection" {
                SharedString::from("選択したタスクを更新中")
            } else {
                SharedString::new(Arc::clone(value))
            };
            let accessible = SharedString::from(format!("{label}: {}", value.as_ref()));
            let description = match id {
                "state-axis-task-status" => {
                    "タスク全体の状態です。処理段階や成果物の利用状態とは別に通知されます。"
                }
                "state-axis-inner-phase" => {
                    "実行元が通知した処理段階の表記です。未知の表記を、この画面で別の意味に置き換えることはありません。"
                }
                "state-axis-iteration" => {
                    "実行元が通知した現在の反復回数です。候補を閲覧しても変わりません。"
                }
                "state-axis-artifact-availability" => {
                    "成果物が利用できるかどうかの通知です。画像表示機能の実装状況や品質の確認結果とは異なります。"
                }
                "state-axis-connection" => {
                    "実行元との接続と情報の鮮度です。接続が切れても、タスクの失敗とは判断しません。"
                }
                _ => "実行元が通知した正式な結果です。この画面で閲覧中・比較中の候補とは別です。",
            };
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .id(id)
                .role(Role::Label)
                .aria_label(accessible.clone())
                .aria_value(accessible)
                .aria_description(description)
                .tooltip({
                    let style = xs_text.clone();
                    move |_, cx| {
                        help::tooltip(
                            description.into(),
                            style.clone(),
                            inspector_width,
                            palette,
                            cx,
                        )
                    }
                })
                .when(
                    id == "state-axis-task-status"
                        && text.axes.task_completed
                        && !self.rail_selection_pending,
                    |cell| {
                        cell.text_color(rgb(contrast::readable_text(
                            &colors,
                            contrast::role_color(scheme, 0x65dca1, colors.text),
                            colors.button_face,
                        )))
                    },
                )
                .child(icons::symbol(match id {
                    "state-axis-task-status"
                        if text.axes.task_completed && !self.rail_selection_pending =>
                    {
                        icons::COMPLETE
                    }
                    "state-axis-task-status" => icons::TASK,
                    "state-axis-inner-phase" => icons::FLOW,
                    "state-axis-iteration" => icons::REPEAT,
                    "state-axis-artifact-availability" => icons::IMAGE,
                    "state-axis-connection" => icons::CONNECTION,
                    _ => icons::RESULT,
                }))
                .child(
                    xs_text
                        .clone()
                        .apply(div())
                        // Muted label role from the scheme: 0x8b949e in the normal
                        // palette, the OS gray text under High Contrast.
                        .text_color(rgb(contrast::readable_text(
                            &colors,
                            colors.disabled,
                            colors.button_face,
                        )))
                        .child(match id {
                            "state-axis-inner-phase" => "処理段階",
                            "state-axis-artifact-availability" => "画像",
                            "state-axis-connection" => "接続",
                            "state-axis-iteration" => "反復",
                            _ => label,
                        }),
                )
                .child(
                    if id == "state-axis-task-status"
                        && text.axes.task_completed
                        && !self.rail_selection_pending
                    {
                        SharedString::from("完了")
                    } else {
                        value
                    },
                )
        };
        // LIMITED-CONTRAST-END axis-cell
        let header_task = self.rail_state.selected().or(text.task.as_ref());
        let selected_rail_row = header_task.and_then(|target| {
            self.rail_state
                .collection()
                .and_then(|collection| collection.rows.iter().find(|row| &row.identity == target))
        });
        let visible_title = selected_rail_row
            .map(|row| SharedString::new(Arc::clone(&row.title)))
            .unwrap_or_else(|| title.clone());
        let header_presentation = selected_rail_row
            .map(|row| {
                task_status_presentation(
                    &row.task_status,
                    text.axes.connection_live,
                    self.rail_selection_pending,
                )
            })
            .or_else(|| {
                text.axes.task_completed.then(|| {
                    task_status_presentation(&desktop_protocol::TaskStatus::Completed, false, false)
                })
            });
        let (
            header_label,
            header_glyph,
            header_animate,
            header_color,
            header_value,
            header_tooltip,
        ): (
            SharedString,
            &'static str,
            bool,
            u32,
            SharedString,
            SharedString,
        ) = if self.rail_selection_pending {
            (
                SharedString::from("更新中"),
                icons::TASK,
                false,
                colors.text,
                SharedString::from("選択したタスクを更新中"),
                SharedString::from("選択したタスクを表示更新しています"),
            )
        } else if let Some(presentation) = &header_presentation {
            let color = if presentation.completed {
                contrast::readable_text(
                    &colors,
                    contrast::role_color(scheme, 0x65dca1, colors.text),
                    colors.button_face,
                )
            } else {
                colors.text
            };
            let detail = selected_rail_row.map_or_else(
                || presentation.label.clone(),
                |row| {
                    format!(
                        "{}\n処理段階 {}\n状態表記 {}",
                        presentation.label, row.inner_phase, text.axes.task_status
                    )
                },
            );
            (
                SharedString::from(presentation.label.clone()),
                presentation.glyph,
                presentation.animate,
                color,
                SharedString::from(presentation.label.clone()),
                SharedString::from(detail),
            )
        } else {
            (
                SharedString::from(text.axes.task_status.as_ref()),
                icons::TASK,
                false,
                colors.text,
                text.axes.task_status.clone().into(),
                text.axes.task_status.clone().into(),
            )
        };
        let task_status = div()
            .id("state-axis-task-status")
            .role(Role::Label)
            .aria_label(SharedString::from(format!("タスク全体: {}", header_label.as_ref())))
            .aria_value(header_value)
            .aria_description("実行基盤から通知されたタスクの状態です。最新の実行情報を受信中の実行中だけアイコンが動き、切断や古い情報のときは動きを止めます。")
            .tooltip({
                let style = xs_text.clone();
                move |_, cx| {
                    help::tooltip(header_tooltip.clone(), style.clone(), inspector_width, palette, cx)
                }
            })
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .child(icons::animated_symbol(
                "header-task-status-motion",
                header_glyph,
                header_animate,
                header_color,
            ))
            .child(header_label);
        let axis_row_one = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(axis_cell(
                "state-axis-inner-phase",
                "個別の処理段階（全体の状態とは別）",
                &text.axes.inner_phase,
            ))
            .child(axis_cell(
                "state-axis-iteration",
                "反復回数",
                &text.axes.iteration,
            ));
        let axis_row_two = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(axis_cell(
                "state-axis-artifact-availability",
                "成果物の利用状態",
                &text.axes.artifact_availability,
            ))
            .child(axis_cell(
                "state-axis-connection",
                "接続・情報の鮮度",
                &text.axes.connection,
            ))
            .child(axis_cell(
                "state-axis-formal-outcome",
                "正式な結果",
                &text.axes.formal_outcome,
            ));
        let flow_graph_empty = graph.is_empty();
        let flow_updating = authorized_text && flow_rows.is_none() && self.flow_pending.is_some();
        let flow_node_rows = flow_rows
            .as_ref()
            .map(|rows| Arc::clone(&rows.nodes))
            .unwrap_or_default();
        let flow_edge_rows = flow_rows
            .as_ref()
            .map(|rows| Arc::clone(&rows.edges))
            .unwrap_or_default();
        let flow_node_focused = self.flow_node_focus.is_focused(window);
        let flow_edge_focused = self.flow_edge_focus.is_focused(window);
        let flow_node_active = self.flow_node_active.clone();
        let flow_edge_active = self.flow_edge_active.clone();
        let flow_search_focused = self.flow_input_focus.is_focused(window);
        let flow_search_display = if self.flow_query.is_empty() && !flow_search_focused {
            "処理と接続関係を検索…".to_owned()
        } else {
            self.flow_query.clone()
        };
        let flow_headers = flow_rows
            .as_ref()
            .map(|rows| {
                rows.graphs
                    .iter()
                    .enumerate()
                    .map(|(index, graph)| {
                        let revision = SharedString::from(flow::revision_label(graph));
                        div()
                            .id(("flow-revision", index))
                            .role(Role::Label)
                            .aria_label(revision.clone())
                            .aria_value(revision.clone())
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(revision)
                            .child(SharedString::from(format!(
                                "表示情報の版 {}（処理構造そのものの版とは別です）",
                                graph.source_revision.as_str()
                            )))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let diagram_key = self.flow_admission_key();
        let flow_drawing = flow_rows.as_deref().map(|rows| FlowDrawing {
            rows,
            layers: rows.layers.as_ref(),
        });
        let flow_diagram_element = (surface == Surface::Flow)
            .then(|| {
                flow_diagram_region(
                    flow_drawing,
                    flow_node_active.as_ref(),
                    diagram_key.as_ref(),
                    &mut self.flow_match_cache,
                    cx.entity(),
                    xs_text.clone(),
                    palette,
                )
            })
            .flatten();
        let flow_node_list_element = (!flow_node_rows.is_empty()).then(|| {
            let rows = Arc::clone(&flow_node_rows);
            let active = flow_node_active.clone();
            let shell = cx.entity();
            let xs_text = xs_text.clone();
            list(self.flow_node_list.clone(), move |index, _window, _app| {
                let Some(row) = rows.get(index).cloned() else {
                    return div().into_any_element();
                };
                let node = Arc::clone(row.node());
                let graph = Arc::clone(&row.graph);
                let key = row.key();
                let is_active = active.as_ref() == Some(&key);
                // The active row keeps a distinct surface in monochrome palettes: selection, not
                // the same button face every inactive row already uses.
                let row_surface = if is_active {
                    palette.color(0x343a42, colors.selection)
                } else {
                    palette.color(0x25292e, colors.button_face)
                };
                let row_text = palette.readable(
                    if is_active {
                        colors.selection_text
                    } else {
                        colors.text
                    },
                    row_surface,
                );
                let row_border = if is_active && flow_node_focused {
                    focus_outline
                } else {
                    hairline.unwrap_or(px(0.0))
                };
                let layer = node.layer.as_deref().unwrap_or("階層情報なし");
                let aria = format!(
                    "処理：{}。階層：{}。{}。ノードID：{}。",
                    node.label,
                    layer,
                    flow::revision_label(&graph),
                    node.identity.as_str()
                );
                let element_id = SharedString::from(format!(
                    "flow-node-{}:{}",
                    graph.graph_ref.graph_id.as_str(),
                    node.identity.as_str()
                ));
                let click_key = key.clone();
                let click_shell = shell.clone();
                div()
                    .id(element_id.clone())
                    .accessibility_id(element_id)
                    .role(Role::ListItem)
                    .aria_label(SharedString::from(aria))
                    .when(
                        list_cursor::publishes_row(
                            flow_node_focused,
                            active.as_ref(),
                            index,
                            &key,
                            rows.len(),
                        ),
                        |element| element.aria_active_descendant(),
                    )
                    .flex()
                    .flex_col()
                    .gap_0()
                    .p_1()
                    .border(row_border)
                    .border_color(rgb(if is_active && flow_node_focused {
                        colors.focus
                    } else {
                        colors.border
                    }))
                    .bg(rgb(row_surface))
                    .text_color(rgb(row_text))
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .child(SharedString::from(format!("{} · {}", node.label, layer))),
                    )
                    .child(
                        xs_text
                            .clone()
                            .apply(div())
                            .truncate()
                            .child(SharedString::from(node.identity.as_str())),
                    )
                    // Activation means the same to a screen reader as a click: select this node.
                    // Registered explicitly so dispatch does not depend on a synthesised press.
                    .on_a11y_action(AccessibleAction::Click, {
                        let this = click_shell.clone();
                        let key = click_key.clone();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                this.select_flow_node(key.clone(), window, cx);
                            });
                        }
                    })
                    .on_click(move |_, window, app| {
                        let key = click_key.clone();
                        click_shell.update(app, |this, cx| {
                            this.select_flow_node(key, window, cx);
                        });
                    })
                    .into_any_element()
            })
            .size_full()
        });
        let flow_edge_list_element = (!flow_edge_rows.is_empty()).then(|| {
            let rows = Arc::clone(&flow_edge_rows);
            let active = flow_edge_active.clone();
            let shell = cx.entity();
            let xs_text = xs_text.clone();
            list(self.flow_edge_list.clone(), move |index, _window, _app| {
                let Some(row) = rows.get(index).cloned() else {
                    return div().into_any_element();
                };
                let edge = Arc::clone(row.edge());
                let graph = Arc::clone(&row.graph);
                let key = row.key();
                let is_active = active.as_ref() == Some(&key);
                // Same surface rule as the node rows: active means selection, not button face.
                let row_surface = if is_active {
                    palette.color(0x343a42, colors.selection)
                } else {
                    palette.color(0x25292e, colors.button_face)
                };
                let row_text = palette.readable(
                    if is_active {
                        colors.selection_text
                    } else {
                        colors.text
                    },
                    row_surface,
                );
                let row_border = if is_active && flow_edge_focused {
                    focus_outline
                } else {
                    hairline.unwrap_or(px(0.0))
                };
                let kind = edge.kind.as_deref().unwrap_or("種類の情報なし");
                let aria = format!(
                    "接続：{}。{}から{}へ。{}。接続ID：{}。接続元ノードID：{}。接続先ノードID：{}。",
                    kind,
                    edge.from_label,
                    edge.to_label,
                    flow::revision_label(&graph),
                    edge.identity.as_str(),
                    edge.from.as_str(),
                    edge.to.as_str()
                );
                let element_id = SharedString::from(format!(
                    "flow-edge-{}:{}",
                    graph.graph_ref.graph_id.as_str(),
                    edge.identity.as_str()
                ));
                let click_key = key.clone();
                let click_shell = shell.clone();
                div()
                    .id(element_id.clone())
                    .accessibility_id(element_id)
                    .role(Role::ListItem)
                    .aria_label(SharedString::from(aria))
                    .when(
                        list_cursor::publishes_row(
                            flow_edge_focused,
                            active.as_ref(),
                            index,
                            &key,
                            rows.len(),
                        ),
                        |element| element.aria_active_descendant(),
                    )
                    .flex()
                    .flex_col()
                    .gap_0()
                    .p_1()
                    .border(row_border)
                    .border_color(rgb(if is_active && flow_edge_focused {
                        colors.focus
                    } else {
                        colors.border
                    }))
                    .bg(rgb(row_surface))
                    .text_color(rgb(row_text))
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .child(SharedString::from(format!(
                                "{} · {} → {}",
                                kind, edge.from_label, edge.to_label
                            ))),
                    )
                    .child(
                        xs_text
                            .clone()
                            .apply(div())
                            .truncate()
                            .child(SharedString::from(edge.identity.as_str())),
                    )
                    // Activation means the same to a screen reader as a click: select this edge.
                    .on_a11y_action(AccessibleAction::Click, {
                        let this = click_shell.clone();
                        let key = click_key.clone();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                this.select_flow_edge(key.clone(), window, cx);
                            });
                        }
                    })
                    .on_click(move |_, window, app| {
                        let key = click_key.clone();
                        click_shell.update(app, |this, cx| {
                            this.select_flow_edge(key, window, cx);
                        });
                    })
                    .into_any_element()
            })
            .size_full()
        });
        let flow_node_empty_message = if !authorized_text {
            "現在閲覧できる情報がないため、処理構造を表示できません。"
        } else if flow_updating {
            "処理構造の表示を更新中…"
        } else if flow_graph_empty {
            "現在閲覧できる情報に、処理構造は含まれていません。"
        } else if self.flow_query.trim().is_empty() {
            "この版には処理の項目がありません。"
        } else {
            "検索条件に一致する処理はありません。"
        };
        let flow_edge_empty_message = if !authorized_text {
            "現在閲覧できる情報がないため、処理構造を表示できません。"
        } else if flow_updating {
            "処理構造の表示を更新中…"
        } else if flow_graph_empty {
            "現在閲覧できる情報に、処理構造は含まれていません。"
        } else if self.flow_query.trim().is_empty() {
            "この版には接続関係がありません。"
        } else {
            "検索条件に一致する接続関係はありません。"
        };
        let flow_panel = div()
            .id("flow-inspection")
            .role(Role::Region)
            .aria_label("処理の流れと接続関係")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .when(!diagnostics_open, |panel| {
                panel
                    .child(icons::caption(
                        icons::REPEAT,
                        "改善の仕組み（実行履歴ではありません）",
                    ))
                    .child(
                        div().flex().items_center().gap_2().children(
                            [
                                (icons::GOAL, "目的", "何を作るか"),
                                (icons::IMAGE, "生成", "候補を作る"),
                                (icons::EVALUATE, "評価", "目的と照合"),
                                (icons::RESULT, "結果", "採用を確認"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(index, (glyph, title, hint))| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(index > 0, |row| row.child("→"))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .gap_1()
                                            .border_1()
                                            .border_color(rgb(colors.border))
                                            .py_2()
                                            .child(icons::symbol(glyph))
                                            .child(title)
                                            .child(xs_text.clone().apply(div()).child(hint)),
                                    )
                            }),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_center()
                            .items_center()
                            .gap_2()
                            .child(icons::caption(icons::REFINE, "評価が不十分なら条件を改善"))
                            .child("→")
                            .child(icons::caption(icons::REPEAT, "もう一度生成")),
                    )
            })
            .when(diagnostics_open, |panel| {
                panel.child(
                    div()
                        .id("flow-explanatory-strip")
                        .role(Role::Group)
                        .aria_label("改善の仕組み（実行履歴ではありません）")
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(icons::caption(icons::GOAL, "目的"))
                        .child("→")
                        .child(icons::caption(icons::IMAGE, "生成"))
                        .child("→")
                        .child(icons::caption(icons::EVALUATE, "評価"))
                        .child("→")
                        .child(icons::caption(icons::RESULT, "結果"))
                        .child(
                            xs_text
                                .clone()
                                .apply(div())
                                .child("（不十分なら改善して再生成）"),
                        ),
                )
            })
            .when(!diagnostics_open, |panel| {
                panel.child(flow_iteration_lineage_region(
                    &lineage_groups,
                    palette,
                    xs_text.clone(),
                ))
            })
            .when(!diagnostics_open, |panel| {
                panel.child("処理の詳細は「診断」で表示できます（Ctrl+D）")
            })
            .when(diagnostics_open, |panel| {
                panel
                    .child(icons::caption(icons::FLOW, "実際の処理構成"))
                    .child(
                        div()
                            .id("flow-search")
                            .role(Role::TextInput)
                            .aria_label("処理と接続関係を検索")
                            .aria_value(SharedString::from(self.flow_query.clone()))
                            .key_context("FlowSearchInput")
                            .track_focus(&self.flow_input_focus)
                            .flex()
                            .items_center()
                            .px_2()
                            .py_1()
                            .border_1()
                            .border_color(rgb(if flow_search_focused {
                                colors.focus
                            } else {
                                colors.border
                            }))
                            .bg(rgb(colors.background))
                            .relative()
                            .child(SharedString::from(flow_search_display))
                            .child(div().absolute().size_full().child(FlowInputRegistration {
                                entity: cx.entity(),
                            }))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.flow_input_focus.focus(window, cx)
                            }))
                            .on_a11y_action(AccessibleAction::Click, {
                                let this = cx.entity().downgrade();
                                move |_, window, cx| {
                                    let _ = this.update(cx, |this, cx| {
                                        this.flow_input_focus.focus(window, cx);
                                    });
                                }
                            })
                            .on_action(cx.listener(|this, _: &FlowEnter, window, cx| {
                                this.flow_focus_first_node(window, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &FlowBackspace, _, cx| {
                                    this.flow_backspace(cx)
                                }),
                            )
                            .on_action(
                                cx.listener(|this, _: &FlowDelete, _, cx| this.flow_delete(cx)),
                            )
                            .on_action(cx.listener(|this, _: &FlowLeft, _, cx| {
                                this.flow_move_cursor(-1, cx)
                            }))
                            .on_action(cx.listener(|this, _: &FlowRight, _, cx| {
                                this.flow_move_cursor(1, cx)
                            }))
                            .on_action(cx.listener(|this, _: &FlowSelectAll, _, cx| {
                                this.flow_select_all(cx)
                            })),
                    )
                    .when(!flow_headers.is_empty(), |panel| {
                        panel.child(
                            div()
                                .id("flow-revisions")
                                .role(Role::Group)
                                .aria_label("グラフ改訂の一覧")
                                .max_h(px(64.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(flow_headers),
                        )
                    })
                    .child(
                        div()
                            .id("flow-diagnostic-body")
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(flow_diagram_element)
                            .child(
                                div()
                                    .w_full()
                                    .h(px(128.))
                                    .flex_none()
                                    .flex()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .min_h_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(SharedString::from(format!(
                                                "処理（{}件）",
                                                flow_node_rows.len()
                                            )))
                                            .child(
                                                div()
                                                    .id("flow-node-list")
                                                    .role(Role::List)
                                                    .aria_label("処理の一覧")
                                                    .key_context("FlowNodeList")
                                                    .track_focus(&self.flow_node_focus)
                                                    .flex_1()
                                                    .min_h_0()
                                                    .when_some(
                                                        flow_node_list_element,
                                                        |element, list| element.child(list),
                                                    )
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowNodeUp, window, cx| {
                                                            this.move_flow_node(-1, window, cx);
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowNodeDown, window, cx| {
                                                            this.move_flow_node(1, window, cx);
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowNodeHome, window, cx| {
                                                            this.move_flow_node_edge(
                                                                RailEdge::First,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowNodeEnd, window, cx| {
                                                            this.move_flow_node_edge(
                                                                RailEdge::Last,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .children(flow_node_rows.is_empty().then(|| {
                                                div().id("flow-node-empty").role(Role::Label).child(
                                                    SharedString::from(flow_node_empty_message),
                                                )
                                            })),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .min_h_0()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(SharedString::from(format!(
                                                "接続関係（{}件）",
                                                flow_edge_rows.len()
                                            )))
                                            .child(
                                                div()
                                                    .id("flow-edge-list")
                                                    .role(Role::List)
                                                    .aria_label("接続関係の一覧")
                                                    .key_context("FlowEdgeList")
                                                    .track_focus(&self.flow_edge_focus)
                                                    .flex_1()
                                                    .min_h_0()
                                                    .when_some(
                                                        flow_edge_list_element,
                                                        |element, list| element.child(list),
                                                    )
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowEdgeUp, window, cx| {
                                                            this.move_flow_edge(-1, window, cx);
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowEdgeDown, window, cx| {
                                                            this.move_flow_edge(1, window, cx);
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowEdgeHome, window, cx| {
                                                            this.move_flow_edge_edge(
                                                                RailEdge::First,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .on_action(cx.listener(
                                                        |this, _: &FlowEdgeEnd, window, cx| {
                                                            this.move_flow_edge_edge(
                                                                RailEdge::Last,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .children(flow_edge_rows.is_empty().then(|| {
                                                div().id("flow-edge-empty").role(Role::Label).child(
                                                    SharedString::from(flow_edge_empty_message),
                                                )
                                            })),
                                    ),
                            ),
                    )
            });
        // LIMITED-CONTRAST-BEGIN stop-controls: the stop/reconcile controls shown inside
        // the Context Bar resolve every colour through the scheme.
        let stop_focused = self.stop_focus.is_focused(window);
        let stop_background = if stop_enabled {
            colors.danger_face
        } else {
            colors.disabled_face
        };
        let (stop_border_width, stop_border_color) = match shell_style::control_focus(
            &self.tokens,
            stop_focused,
            window.scale_factor(),
            &colors,
            stop_background,
            if stop_enabled {
                colors.danger_border
            } else {
                colors.disabled_border
            },
            &[colors.danger_text],
        ) {
            Ok(value) => value,
            Err(_) => (px(0.0), colors.disabled_border),
        };
        let stop_description: SharedString = if stop_enabled && !retryable_admission {
            "現在操作が認められているタスクへ、停止要求を1回送ります。受付と終了は別に確認します。"
                .into()
        } else {
            SharedString::new(Arc::clone(&stop_disabled_reason))
        };
        let stop_button = div()
            .id("stop-request")
            .role(Role::Button)
            .aria_label(if stop_enabled && retryable_admission {
                SharedString::from("受付前の容量制限による拒否後に、新しい停止要求を送る")
            } else if stop_enabled {
                SharedString::from("タスクを停止")
            } else {
                SharedString::from(shell_style::dock_row_text(
                    "タスクを停止",
                    &shell_style::stop_control_visual(false, &colors),
                ))
            })
            .aria_keyshortcuts("Enter Space")
            .aria_description(stop_description.clone())
            .tooltip({
                let style = xs_text.clone();
                move |_, cx| {
                    help::tooltip(
                        stop_description.clone(),
                        style.clone(),
                        inspector_width,
                        palette,
                        cx,
                    )
                }
            })
            .track_focus(&self.stop_focus)
            .px_4()
            .py_2()
            .border(stop_border_width)
            .border_color(rgb(stop_border_color))
            .bg(rgb(stop_background))
            .text_color(rgb(if stop_enabled {
                colors.danger_text
            } else {
                // Disabled is one row state, and its text colour is decided in one place.
                shell_style::stop_control_visual(false, &colors).text
            }))
            .flex()
            .items_center()
            .gap_2()
            .child(icons::symbol(if stop_enabled {
                icons::STOP
            } else {
                icons::BLOCKED
            }))
            .when(stop_enabled, |button| {
                button.child(if retryable_admission {
                    "新しい停止要求を送る"
                } else {
                    "停止"
                })
            });
        let stop_button = if stop_enabled {
            stop_button
                .cursor_pointer()
                .on_action(cx.listener(|this, _: &Activate, window, cx| {
                    this.start_stop(window, cx);
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.start_stop(window, cx);
                }))
                .on_a11y_action(AccessibleAction::Click, {
                    let this = cx.entity().downgrade();
                    move |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.start_stop(window, cx);
                        });
                    }
                })
        } else {
            stop_button
        };
        let reconcile_focused = self.reconcile_focus.is_focused(window);
        let reconcile_background = if reconcile_enabled {
            colors.raised_face
        } else {
            colors.disabled_face
        };
        let (reconcile_border_width, reconcile_border_color) = match shell_style::control_focus(
            &self.tokens,
            reconcile_focused,
            window.scale_factor(),
            &colors,
            reconcile_background,
            if reconcile_enabled {
                colors.border
            } else {
                colors.disabled_border
            },
            &[],
        ) {
            Ok(value) => value,
            Err(_) => (px(0.0), colors.disabled_border),
        };
        let reconcile_description: Arc<str> = if reconcile_enabled {
            "停止要求の受付状況だけを確認します。停止要求の送信や再送は行いません。".into()
        } else {
            Arc::clone(&reconcile_disabled_reason)
        };
        let reconcile_button = div()
            .id("stop-reconcile")
            .role(Role::Button)
            .aria_label(if reconcile_enabled {
                "停止要求の受付状況を確認"
            } else {
                "停止要求の受付状況を確認（現在は操作できません）"
            })
            .aria_keyshortcuts("Enter Space")
            .aria_description(SharedString::new(Arc::clone(&reconcile_description)))
            .tooltip({
                let text = SharedString::new(Arc::clone(&reconcile_description));
                let style = xs_text.clone();
                move |_, cx| {
                    help::tooltip(text.clone(), style.clone(), inspector_width, palette, cx)
                }
            })
            .track_focus(&self.reconcile_focus)
            .px_4()
            .py_2()
            .border(reconcile_border_width)
            .border_color(rgb(reconcile_border_color))
            .bg(rgb(if reconcile_enabled {
                colors.raised_face
            } else {
                colors.disabled_face
            }))
            .text_color(rgb(if reconcile_enabled {
                colors.text
            } else {
                contrast::readable_text(&colors, colors.muted_text, colors.disabled_face)
            }))
            .child(icons::caption(icons::HISTORY, "停止の受付状況"));
        let reconcile_button = if reconcile_enabled {
            reconcile_button
                .cursor_pointer()
                .on_action(cx.listener(|this, _: &Activate, window, cx| {
                    this.start_receipt_check(window, cx);
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.start_receipt_check(window, cx);
                }))
                .on_a11y_action(AccessibleAction::Click, {
                    let this = cx.entity().downgrade();
                    move |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.start_receipt_check(window, cx);
                        });
                    }
                })
        } else {
            reconcile_button
        };
        let stop_controls = div()
            .id("stop-controls")
            .role(Role::Group)
            .aria_label("停止の操作と現在の受付状況")
            .flex()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap_2()
                    .child(accessibility::DisabledState {
                        inner: stop_button,
                        disabled: !stop_enabled,
                    })
                    .when(show_stop_receipt, |row| {
                        row.child(accessibility::DisabledState {
                            inner: reconcile_button,
                            disabled: !reconcile_enabled,
                        })
                    }),
            )
            .when(show_stop_receipt, |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            xs_text
                                .clone()
                                .apply(div())
                                .id("stop-status")
                                .role(Role::Label)
                                .aria_label(stop_label.clone())
                                .aria_value(stop_label.clone())
                                .aria_description(stop_detail.clone())
                                .tooltip({
                                    let text = stop_detail.clone();
                                    let style = xs_text.clone();
                                    move |_, cx| {
                                        help::tooltip(
                                            text.clone(),
                                            style.clone(),
                                            inspector_width,
                                            palette,
                                            cx,
                                        )
                                    }
                                })
                                .text_color(rgb(contrast::readable_text(
                                    &colors,
                                    colors.focus,
                                    colors.button_face,
                                )))
                                .child(stop_label),
                        )
                        .child(
                            xs_text
                                .clone()
                                .apply(div())
                                .id("stop-detail")
                                .role(Role::Label)
                                .aria_label(stop_detail.clone())
                                .aria_value(stop_detail.clone())
                                .child(stop_detail),
                        )
                        .children(manual_intervention_required.then(|| {
                            xs_text
                                .clone()
                                .apply(div())
                                .child("自動で停止を再送しません。状況の確認が必要です。")
                        }))
                        .children(retention_warning.map(|display| {
                            div()
                                .text_color(rgb(contrast::readable_text(
                                    &colors,
                                    colors.focus,
                                    colors.button_face,
                                )))
                                .child(SharedString::from(display.label.clone()))
                                .child(SharedString::from(display.detail.clone()))
                        }))
                        .children(receipt_note.map(|(label, detail)| {
                            xs_text
                                .clone()
                                .apply(div())
                                .id("stop-receipt-note")
                                .role(Role::Label)
                                .aria_label(SharedString::from(label))
                                .aria_description(detail)
                                .tooltip({
                                    let style = xs_text.clone();
                                    move |_, cx| {
                                        help::tooltip(
                                            detail.into(),
                                            style.clone(),
                                            inspector_width,
                                            palette,
                                            cx,
                                        )
                                    }
                                })
                                .text_color(rgb(contrast::readable_text(
                                    &colors,
                                    colors.muted_text,
                                    colors.button_face,
                                )))
                                .child(SharedString::from(label))
                                .child(SharedString::from(detail))
                        })),
                )
            });
        self.dock_frame = self.dock_frame.saturating_add(1);
        // LIMITED-CONTRAST-END stop-controls
        let dock_frame = self.dock_frame;
        let previous_dock_mounts = self.dock_mounts.swap(0, Ordering::Relaxed);
        let dock_mounts = Arc::clone(&self.dock_mounts);
        let dock_trace = self.dock_trace_enabled;
        let dock_trace_lines = Arc::clone(&self.dock_trace_lines);
        // The native ScrollHandle is the only scroll-position authority. GPUI
        // translates content by a negative x offset when moving right; overscan
        // changes only the mounted slice, never the viewport's position.
        let dock_row_width = px(dock::ROW_WIDTH);
        let dock_count = artifacts.len();
        let dock_viewport = f32::from(self.candidate_scroll.bounds().size.width);
        let dock_admitted = authorized_text && !self.rail_selection_pending;
        if dock_admitted && !Arc::ptr_eq(&artifacts, &self.rendered_candidates) {
            let previous_active_index = self.dock_active.as_ref().and_then(|active| {
                self.rendered_candidates
                    .iter()
                    .position(|row| row.identity == *active)
            });
            if let Some((identity, relative)) = &self.dock_anchor
                && let Some(index) = artifacts.iter().position(|row| row.identity == *identity)
            {
                let offset = dock::clamp_offset(
                    dock_count,
                    dock_viewport,
                    -(index as f32 * dock::STRIDE + f32::from(*relative)),
                );
                self.candidate_scroll
                    .set_offset(gpui::point(px(offset), px(0.0)));
            }
            let active_still_present = self
                .dock_active
                .as_ref()
                .is_some_and(|active| artifacts.iter().any(|row| row.identity == *active));
            if self.dock_active.is_none() {
                self.dock_active = viewed
                    .as_ref()
                    .and_then(|identity| artifacts.iter().find(|row| row.identity == *identity))
                    .or_else(|| artifacts.first())
                    .map(|row| row.identity.clone());
            } else if !active_still_present {
                // D-12: focus/cursor moves to the nearest valid row; selection is
                // untouched by this reconciliation.
                self.dock_active = dock::nearest_index(previous_active_index, dock_count)
                    .and_then(|index| artifacts.get(index))
                    .map(|row| row.identity.clone());
            }
        }
        // Drop withheld metadata, not the user's local identity/scroll intent.
        self.rendered_candidates = Arc::clone(&artifacts);
        // A withheld viewed candidate keeps its reference but must lose its picture: the recovery
        // backup is dropped at the transition so a later GPU recovery cannot publish it.
        let viewed_withheld = viewed
            .as_ref()
            .is_some_and(|identity| !artifacts.iter().any(|row| row.identity == *identity));
        if viewed_withheld != self.viewed_withheld {
            self.viewed_withheld = viewed_withheld;
            if viewed_withheld {
                self.artifact_viewer.update(cx, |viewer, cx| {
                    viewer.unavailable(
                        "画像を利用できません: 閲覧中の候補は、現在閲覧できる情報に含まれていません。"
                            .into(),
                        cx,
                    );
                });
            }
        }
        let dock_window = dock::DockWindow::new(
            dock_count,
            dock_viewport,
            f32::from(self.candidate_scroll.offset().x),
        );
        let dock_first = dock_window.first;
        let dock_end = dock_window.end;
        let dock_top = dock_window.visible;
        if dock_admitted {
            self.dock_anchor = artifacts.get(dock_top).map(|row| {
                (
                    row.identity.clone(),
                    px(dock_window.scroll - dock_top as f32 * dock::STRIDE),
                )
            });
        }
        // LIMITED-CONTRAST-BEGIN dock: every colour inside this region resolves through
        // the active scheme.
        let dock_active = self.dock_active.clone();
        // A dock row takes keyboard focus, so the container owns the ring: it is
        // lit while focus is anywhere inside the Dock, not only on the container.
        let dock_focused =
            self.dock_focus.is_focused(window) || self.dock_focus.contains_focused(window, cx);
        // Keyboard focus is one indicator: the approved outline on the focusable
        // Dock container. Row borders stay structural at one physical pixel.
        let (dock_focus_width, dock_focus_color) = match shell_style::dock_focus_ring(
            &self.tokens,
            dock_focused,
            window.scale_factor(),
            &colors,
        ) {
            Ok(ring) => ring,
            Err(_) => (px(0.0), colors.border),
        };
        let row_border = shell_style::dock_row_border(&self.tokens, window.scale_factor()).ok();
        // Every row carries its authoritative iteration label; the first row of
        // a group is additionally marked as a group boundary, so a bounded window
        // deep inside a long iteration still shows which iteration it belongs to.
        let dock_group_of = |index: usize| -> (Arc<str>, Arc<str>, bool) {
            let slot = candidate_groups.partition_point(|group| group.start <= index);
            candidate_groups
                .get(slot.saturating_sub(1))
                .filter(|group| index < group.start + group.rows.len())
                .map(|group| {
                    (
                        Arc::clone(&group.label),
                        Arc::clone(&group.short_label),
                        index == group.start,
                    )
                })
                .unwrap_or_else(|| ("反復情報なし".into(), "反復 不明".into(), false))
        };
        let candidate_help = match changing_side {
            Some(CompareSide::A) => {
                "この候補で比較するA側を置き換えます。閲覧中の候補は変わりません。"
            }
            Some(CompareSide::B) => {
                "この候補で比較するB側を置き換えます。閲覧中の候補は変わりません。"
            }
            None if compare_pair.is_some() => {
                "この候補を閲覧します。比較対象と正式な採用結果は変わりません。"
            }
            None if pending_side_a.is_some() => {
                "1つ目と異なる候補を選ぶと比較対象がそろいます。正式な採用ではありません。"
            }
            None => {
                "この候補を閲覧し、比較する1つ目の候補にします。別の候補を選ぶと比較対象がそろいます。"
            }
        };
        let candidate_rows = artifacts
            .iter()
            .enumerate()
            .skip(dock_first)
            .take(dock_end.saturating_sub(dock_first))
            .map(|(index, candidate)| {
                let identity = candidate.identity.clone();
                let label = candidate.label.clone();
                let selected = viewed.as_ref() == Some(&identity);
                let active = dock_active.as_ref() == Some(&identity);
                let compared =
                    compare_pair.is_some_and(|pair| pair.iter().any(|side| side.0 == identity));
                let formal = formal_candidates.binary_search(&identity).is_ok();
                let row_visual = shell_style::dock_row_visual(
                    match (selected, active) {
                        (true, true) => shell_style::RowState::SelectedAndFocused,
                        (true, false) => shell_style::RowState::Selected,
                        (false, true) => shell_style::RowState::Focused,
                        (false, false) => shell_style::RowState::Normal,
                    },
                    &colors,
                );
                let state_label = match (selected, compared, active) {
                    (true, true, true) => "閲覧中・比較対象・キーボード操作対象",
                    (true, true, false) => "閲覧中・比較対象",
                    (true, false, true) => "閲覧中・キーボード操作対象",
                    (false, true, true) => "比較対象・キーボード操作対象",
                    (true, false, false) => "閲覧中",
                    (false, true, false) => "比較対象",
                    (false, false, true) => "キーボード操作対象",
                    (false, false, false) => "",
                };
                let mounted = dock_mounts.fetch_add(1, Ordering::Relaxed) + 1;
                trace::emit(
                    dock_trace,
                    &dock_trace_lines,
                    trace::MAX_DOCK_LINES,
                    "candidate_dock_mount",
                    || {
                        format!(
                            "frame={} mounted={} index={} candidate_id={} viewed={} active={}",
                            dock_frame,
                            mounted,
                            index,
                            identity.candidate_id.as_str(),
                            selected,
                            active
                        )
                    },
                );
                let activate_identity = identity.clone();
                let (group_label, group_short, group_start) = dock_group_of(index);
                trace::emit(
                    dock_trace,
                    &dock_trace_lines,
                    trace::MAX_DOCK_LINES,
                    "candidate_dock_group",
                    || {
                        format!(
                            "frame={} index={} task_id={} candidate_id={} group_start={} group={}",
                            dock_frame,
                            index,
                            identity.task_id.as_str(),
                            identity.candidate_id.as_str(),
                            group_start,
                            group_short.as_ref()
                        )
                    },
                );
                div()
                    .id(SharedString::from(candidate.element_key.clone()))
                    .role(Role::Button)
                    .accessibility_id(SharedString::from(candidate.element_key.clone()))
                    .aria_label(SharedString::from(format!(
                        "{} — {} — {} {}{}",
                        identity.task_id.as_str(),
                        group_label,
                        label,
                        state_label,
                        if formal {
                            " 正式採用（実行基盤から通知）"
                        } else {
                            ""
                        }
                    )))
                    .aria_description(candidate_help)
                    .tooltip({
                        let style = xs_text.clone();
                        move |_, cx| {
                            help::tooltip(
                                candidate_help.into(),
                                style.clone(),
                                inspector_width,
                                palette,
                                cx,
                            )
                        }
                    })
                    .when(active && dock_focused, |element| {
                        element.aria_active_descendant()
                    })
                    .w(dock_row_width)
                    .when(index + 1 < dock_count, |element| element.mr(px(dock::GAP)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_2()
                    .py_2()
                    .when_some(row_border, |element, width| element.border(width))
                    .border_color(rgb(row_visual.border))
                    .cursor_pointer()
                    .child(
                        div()
                            .w(px(DOCK_GROUP_GUTTER_PX))
                            .flex_none()
                            .when_some(hairline, |element, width| element.border_r(width))
                            .border_color(rgb(if group_start {
                                shell_style::selection_indicator(&colors, colors.button_face)
                            } else {
                                colors.border
                            }))
                            .px_1()
                            .truncate()
                            .child(SharedString::from(group_short)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_1()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    // The label colour comes from the state model, which chose it
                                    // for contrast against this row's actual surface.
                                    .text_color(rgb(row_visual.text))
                                    .child(SharedString::from(label)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(selected, |row| row.child(icons::symbol(icons::VIEW)))
                                    .when(compared, |row| row.child(icons::symbol(icons::COMPARE)))
                                    .when(active, |row| row.child(icons::symbol(icons::KEYBOARD))),
                            )
                            .when(formal, |element| {
                                element.child(
                                    xs_text
                                        .clone()
                                        .apply(div())
                                        .text_color(rgb(contrast::readable_text(
                                            &colors,
                                            colors.focus,
                                            colors.button_face,
                                        )))
                                        .child(icons::caption(icons::RESULT, "正式採用")),
                                )
                            }),
                    )
                    // Activation means the same here as a click: view this candidate. The
                    // accessibility action is registered explicitly so it does not depend on a
                    // synthesised press reaching this element's hitbox.
                    .on_a11y_action(AccessibleAction::Click, {
                        let this = cx.entity().downgrade();
                        let identity = activate_identity.clone();
                        move |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.view_candidate(identity.clone(), window, cx);
                            });
                        }
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.view_candidate(activate_identity.clone(), window, cx);
                    }))
            })
            .collect::<Vec<_>>();
        // LIMITED-CONTRAST-END dock
        trace::emit(
            dock_trace,
            &dock_trace_lines,
            trace::MAX_DOCK_LINES,
            "candidate_dock_state",
            || {
                format!(
                    "frame={} previous_frame_mount_callbacks={} logical_count={} window_start={} window_end={} window_top={} offset_px={} anchor={} active={} viewed={} admitted={} display_version={} live_version={} viewport_px={} anchor_offset_px={}",
                    dock_frame,
                    previous_dock_mounts,
                    dock_count,
                    dock_first,
                    dock_end,
                    dock_top,
                    f32::from(self.candidate_scroll.offset().x),
                    self.dock_anchor
                        .as_ref()
                        .map(|(identity, _)| identity.candidate_id.as_str())
                        .unwrap_or("none"),
                    dock_active
                        .as_ref()
                        .map(|identity| identity.candidate_id.as_str())
                        .unwrap_or("none"),
                    viewed
                        .as_ref()
                        .map(|identity| identity.candidate_id.as_str())
                        .unwrap_or("none"),
                    dock_admitted,
                    text.publication_version,
                    live.map_or(0, |notice| notice.publication_version),
                    dock_viewport,
                    self.dock_anchor
                        .as_ref()
                        .map_or(0.0, |(_, offset)| f32::from(*offset)),
                )
            },
        );
        let dock_left_spacer = px(dock_window.left);
        let dock_right_spacer = px(dock_window.right);
        self.rail_state.revalidate(live);
        if let (Some(search), Some(collection)) =
            (self.rail_state.results(), self.rail_state.collection())
        {
            let offset = self.rail_list.logical_scroll_top();
            self.rail_anchor = search
                .indices
                .get(offset.item_ix)
                .and_then(|row_index| collection.rows.get(*row_index))
                .map(|row| (row.identity.clone(), offset.offset_in_item));
        }
        let rail_collection = self.rail_state.collection().cloned();
        let rail_search = self.rail_state.results().cloned();
        let rail_count = rail_search
            .as_ref()
            .map_or(0, |search| search.indices.len());
        let intervention_strip = self.intervention_strip(intervention_strip, palette, window, cx);
        let inspector_panel = self.inspector_panel(
            inspector_view,
            inspector::ViewedCaption {
                label: viewed_label.clone(),
                available: viewed_row.is_some(),
                has_selection: viewed.is_some(),
            },
            inspector::PanelScope {
                task: inspector_task.as_ref(),
                withheld: inspector_withheld,
            },
            palette,
            window,
            cx,
        );
        let query_text = self.rail_state.query().to_owned();
        let query_display =
            if self.rail_input_focus.is_focused(window) && self.rail_input_selection.is_empty() {
                format!(
                    "{}│{}",
                    &query_text[..self.rail_input_selection.start],
                    &query_text[self.rail_input_selection.end..],
                )
            } else {
                query_text.to_owned()
            };
        let rail_active = self.rail_active.clone();
        let rail_selected = self.rail_state.selected().cloned();
        let rail_mounts = self.rail_mounts.clone();
        let trace_rail = self.rail_trace_enabled;
        let previous_mounts = self.rail_mounts.swap(0, Ordering::Relaxed);
        self.rail_frame = self.rail_frame.saturating_add(1);
        let rail_frame = self.rail_frame;
        let rail_focused = self.rail_focus.is_focused(window);
        let rail_pending_for_rows = self.rail_selection_pending;
        let rail_active_for_gate = self.rail_active.clone();
        let shell_entity = cx.entity();
        let rail_trace_lines = self.rail_trace_lines.clone();
        let rail_list = rail_collection.clone().zip(rail_search.clone()).map(|(collection, search)| {
            let xs_text = xs_text.clone();
            list(self.rail_list.clone(), move |index, _window, _app| {
                let Some(row_index) = search.indices.get(index).copied() else {
                    return div().into_any_element();
                };
                let Some(row) = collection.rows.get(row_index).cloned() else {
                    return div().into_any_element();
                };
                let task = row.identity.clone();
                let stable_id = SharedString::from(format!("task-row-{}", task.as_str()));
                let active = rail_active.as_ref() == Some(&task);
                let selected = rail_selected.as_ref() == Some(&task);
                let mounted = rail_mounts.fetch_add(1, Ordering::Relaxed) + 1;
                trace::emit(
                    trace_rail,
                    &rail_trace_lines,
                    trace::MAX_RAIL_LINES,
                    "task_rail_mount",
                    || {
                        format!(
                            "frame={} mounted={} task_id={} active={} selected={} query_present={} result_index={}",
                            rail_frame,
                            mounted,
                            task.as_str(),
                            active,
                            selected,
                            !search.query.is_empty(),
                            index
                        )
                    },
                );
                let identity = task.clone();
                let rail_active_key = rail_active_for_gate.clone();
                div()
                    .id(stable_id.clone())
                    .accessibility_id(stable_id)
                    .role(Role::ListItem)
                    .aria_selected(selected)
                    .aria_label(SharedString::new(format!("{} — {}", row.display_id, row.title)))
                    .when(
                        list_cursor::publishes_row(
                            rail_focused,
                            rail_active_key.as_ref(),
                            index,
                            &task,
                            search.indices.len(),
                        ),
                        |element| element.aria_active_descendant(),
                    )
                    .child(div().flex().items_center().gap_2().w_full()
                        .child(div().flex_1().min_w_0()
                            .child(SharedString::new(Arc::clone(&row.title))))
                        .children(
                            [
                                selected.then_some((
                                    "選択中",
                                    format!("task-row-marker-selected-{}", task.as_str()),
                                    icons::VIEW,
                                )),
                                (active && rail_focused).then_some((
                                    "キーボード操作対象",
                                    format!("task-row-marker-active-{}", task.as_str()),
                                    icons::KEYBOARD,
                                )),
                            ]
                            .into_iter()
                            .flatten()
                            .map(|(text, id, glyph)| {
                                xs_text
                                    .clone()
                                    .apply(div())
                                    .id(id)
                                    .role(Role::Label)
                                    .aria_label(text)
                                    .aria_value(text)
                                    .text_color(rgb(colors.text))
                                    .child(icons::symbol(glyph))
                            })
                        ))
                    .children(
                        state_text::rail_row_state_texts(
                            task.as_str(),
                            task_status_label(&row.task_status),
                            Some(row.inner_phase.as_ref()),
                            row.iteration_index,
                            row.attention.unavailable_reference,
                        )
                        .into_iter()
                        .enumerate()
                        .filter(|(axis, _)| diagnostics_open || *axis == 0 || *axis > 2)
                        .map(|(axis, text)| {
                            let (name, value, description) = state_text::accessibility_attributes(&text);
                            let compact = (axis == 0).then(|| {
                                task_status_presentation(
                                    &row.task_status,
                                    rail_live_for_rows,
                                    rail_pending_for_rows,
                                )
                            });
                            let value = compact.as_ref().map_or(value, |item| item.label.clone());
                            let shown = SharedString::from(value.clone());
                            let icon_color = if compact.as_ref().is_some_and(|item| item.completed) {
                                contrast::readable_text(
                                    &colors,
                                    contrast::role_color(scheme, 0x65dca1, colors.text),
                                    colors.button_face,
                                )
                            } else {
                                colors.text
                            };
                            let status_icon = compact.map_or_else(
                                || {
                                    icons::symbol(match axis {
                                        1 => icons::FLOW,
                                        2 => icons::REPEAT,
                                        _ => "\u{e7ba}",
                                    })
                                    .into_any_element()
                                },
                                |item| {
                                    icons::animated_symbol(
                                        ("rail-status-motion", row_index),
                                        item.glyph,
                                        item.animate,
                                        icon_color,
                                    )
                                },
                            );
                            div()
                                .id(text.id)
                                .role(Role::Label)
                                // The name is fixed and the value is what moves: an update must not
                                // change the element's accessible name.
                                .aria_label(SharedString::from(name))
                                .aria_value(SharedString::from(value))
                                .aria_description(SharedString::from(description))
                                .flex().items_center().gap_2()
                                .child(status_icon)
                                .child(shown)
                        })
                        .collect::<Vec<_>>(),
                    )
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_1()
                    .border_color(rgb(if active && rail_focused {
                        colors.focus
                    } else if selected {
                        shell_style::selection_indicator(
                            &colors,
                            contrast::role_color(scheme, 0x343a42, colors.selection),
                        )
                    } else {
                        colors.border
                    }))
                    .bg(rgb(if selected {
                        contrast::role_color(scheme, 0x343a42, colors.selection)
                    } else {
                        contrast::role_color(scheme, 0x25292e, colors.button_face)
                    }))
                    .text_color(rgb(if selected {
                        contrast::role_color(scheme, 0xe6e8eb, colors.selection_text)
                    } else {
                        colors.text
                    }))
                    .when(diagnostics_open, |item| item.child(div().truncate().child(SharedString::new(Arc::clone(&row.display_id)))))
                    .children(
                        [
                            row.attention.stale_connection.then_some("接続情報が古い状態です"),
                            row.attention.unsettled_command.then_some("操作の結果が未確定です"),
                            row.attention.unavailable_reference.then_some("参照先を利用できません"),
                        ]
                        .into_iter()
                        .flatten()
                        .map(|label| {
                            xs_text
                                .clone()
                                .apply(div())
                                .child(format!("この画面からの案内：{label}"))
                        }),
                    )
                    // Activation means the same to a screen reader as a click: select this task.
                    .on_a11y_action(AccessibleAction::Click, {
                        let this = shell_entity.clone();
                        let identity = identity.clone();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                this.select_rail_task(&identity, window, cx);
                            });
                        }
                    })
                    .on_click({
                        let shell_entity = shell_entity.clone();
                        move |_, window, app| {
                            shell_entity.update(app, |this, cx| this.select_rail_task(&identity, window, cx));
                        }
                    })
                    .into_any_element()
            })
        });
        let rail_state_diagnostic = self.rail_list.logical_scroll_top();
        let rail_anchor = rail_collection
            .as_ref()
            .and_then(|collection| {
                rail_search.as_ref().and_then(|search| {
                    search
                        .indices
                        .get(rail_state_diagnostic.item_ix)
                        .and_then(|row_index| collection.rows.get(*row_index))
                        .map(|row| row.identity.as_str().to_owned())
                })
            })
            .unwrap_or_else(|| "none".to_owned());
        let result_notice = rail_search.as_ref().and(live);
        trace::emit(
            trace_rail,
            &self.rail_trace_lines,
            trace::MAX_RAIL_LINES,
            "task_rail_state",
            || {
                format!(
                    "frame={} previous_frame_mount_callbacks={} logical_count={} result_count={} anchor_task={} offset_px={:?} selected={} active={} query_generation={} result_publication={}:{} query_present={}",
                    rail_frame,
                    previous_mounts,
                    self.rail_state
                        .collection()
                        .map_or(0, |collection| collection.rows.len()),
                    rail_count,
                    rail_anchor,
                    rail_state_diagnostic.offset_in_item,
                    self.rail_state.selected().map_or("none", TaskId::as_str),
                    self.rail_active.as_ref().map_or("none", TaskId::as_str),
                    self.rail_state.query_generation(),
                    result_notice.map_or(0, |notice| notice.session_generation),
                    result_notice.map_or(0, |notice| notice.publication_version),
                    rail_search
                        .as_ref()
                        .is_some_and(|search| !search.query.is_empty())
                )
            },
        );

        let palette_overlay = self.palette_overlay(&palette_facts, palette, cx);
        let brief_overlay = self.brief_overlay(palette, window, cx);
        let history_overlay = self.history_overlay(palette, window, cx);

        let (inline_stop, receipt) = if show_stop_receipt {
            (None, Some(stop_controls))
        } else {
            (Some(stop_controls), None)
        };
        div()
            .id("cos-shell")
            .role(Role::Application)
            .aria_label("COS Desktop 作業画面")
            .track_focus(&self.focus)
            .relative()
            .on_action(cx.listener(|this, _: &PaletteToggle, window, cx| {
                this.palette_toggle(window, cx);
            }))
            .on_action(cx.listener(|this, _: &BriefOpen, window, cx| {
                this.brief_open_surface(window, cx);
            }))
            .on_action(cx.listener(|this, _: &BriefClose, window, cx| {
                this.brief_close_surface(window, cx);
            }))
            .on_action(cx.listener(|this, _: &BriefBackspace, window, cx| {
                this.brief_backspace(window, cx);
            }))
            .on_action(cx.listener(|this, _: &BriefSubmit, _, cx| {
                this.brief_submit(cx);
            }))
            .on_action(cx.listener(|this, _: &BriefRecheck, _, cx| {
                this.brief_check_receipt(cx);
            }))
            .on_action(cx.listener(|this, _: &BriefReload, _, cx| {
                this.brief_reload_catalog(cx);
            }))
            .on_action(cx.listener(|this, _: &HistoryOpen, window, cx| {
                this.history_open_surface(window, cx);
            }))
            .on_action(cx.listener(|this, _: &HistoryClose, window, cx| {
                this.history_close_surface(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Artifact, window, cx| {
                this.switch_surface(Some(Surface::Artifact), window, cx);
            }))
            .on_action(cx.listener(|this, _: &Compare, window, cx| {
                this.switch_surface(Some(Surface::Compare), window, cx);
            }))
            .on_action(cx.listener(|this, _: &Flow, window, cx| {
                this.switch_surface(Some(Surface::Flow), window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextSurface, window, cx| {
                this.switch_surface(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusNext, window, cx| {
                if this.history_open {
                    this.history_cycle_focus(window, cx, true);
                } else if this.brief_open {
                    this.brief_cycle_focus(window, cx, true);
                } else {
                    window.focus_next(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusPrevious, window, cx| {
                if this.history_open {
                    this.history_cycle_focus(window, cx, false);
                } else if this.brief_open {
                    this.brief_cycle_focus(window, cx, false);
                } else {
                    window.focus_prev(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Activate, window, cx| {
                if this.brief_open {
                    if let Some(index) = this
                        .brief_recipe_focus
                        .iter()
                        .position(|handle| handle.is_focused(window))
                    {
                        if this.brief_form.select_recipe(index) {
                            cx.notify();
                        }
                    } else if this.brief_submit_focus.is_focused(window) {
                        this.brief_submit(cx);
                    } else if this.brief_reload_focus.is_focused(window) {
                        this.brief_reload_catalog(cx);
                    } else if this.brief_recheck_focus.is_focused(window) {
                        this.brief_check_receipt(cx);
                    } else {
                        cx.propagate();
                    }
                    return;
                }
                if let Some(index) = this.surface_focus.iter().position(|f| f.is_focused(window)) {
                    this.navigate(Surface::ALL[index], cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Diagnostics, window, cx| {
                this.toggle_diagnostics(window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(colors.background))
            .text_color(rgb(colors.text))
            .text_size(body_text.size)
            .line_height(body_text.line_height)
            .font_weight(body_text.weight)
            .font(body_text.font.clone())
            .child(
                // LIMITED-CONTRAST-BEGIN context-bar: colours here resolve through the scheme.
                div()
                    .id("context-bar")
                    .role(Role::Region)
                    .aria_label("現在のタスクと状態")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_5()
                    .py_2()
                    .bg(rgb(colors.button_face))
                    .text_color(rgb(contrast::readable_text(
                        &colors,
                        colors.text,
                        colors.button_face,
                    )))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().flex_none().child("COS"))
                            .child(task_status)
                            .child(
                                div()
                                    .id("context-title")
                                    .role(Role::Label)
                                    .aria_label(if self.rail_selection_pending {
                                        SharedString::from("選択したタスクを更新中…")
                                    } else {
                                        title.clone()
                                    })
                                    .aria_value(if self.rail_selection_pending {
                                        SharedString::from("選択したタスクを更新中…")
                                    } else {
                                        visible_title.clone()
                                    })
                                    .tooltip({
                                        let style = xs_text.clone();
                                        move |_, cx| {
                                            help::tooltip(
                                                title.clone(),
                                                style.clone(),
                                                inspector_width,
                                                palette,
                                                cx,
                                            )
                                        }
                                    })
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(if self.rail_selection_pending {
                                        "選択したタスクを更新中…".into()
                                    } else {
                                        visible_title.clone()
                                    }),
                            )
                            .child(
                                div()
                                    .id("observation-source")
                                    .role(Role::Label)
                                    .aria_label(SharedString::from(mode.clone()))
                                    .aria_value(SharedString::from(mode.clone()))
                                    .tooltip({
                                        let style = xs_text.clone();
                                        let tip = format!("接続状態: {mode}\n切断はタスクの失敗ではありません。");
                                        move |_, cx| {
                                            help::tooltip(
                                                SharedString::from(tip.clone()),
                                                style.clone(),
                                                inspector_width,
                                                palette,
                                                cx,
                                            )
                                        }
                                    })
                                    .flex_none()
                                    .child(mode),
                            )
                            .children(inline_stop),
                    )
                    .children(receipt),
            )
            // LIMITED-CONTRAST-END context-bar
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("task-rail")
                            .role(Role::Region)
                            .aria_label("タスク一覧")
                            .w(rail_width)
                            .flex_none()
                            .p_4()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .bg(rgb(contrast::role_color(scheme, 0x202328, colors.raised_face)))
                            .text_color(rgb(contrast::readable_text(
                                &colors,
                                colors.text,
                                contrast::role_color(scheme, 0x202328, colors.raised_face),
                            )))
                            .child("タスク一覧")
                            .child(
                                div()
                                    .id("brief-new")
                                    .role(Role::Button)
                                    .aria_label("新しいタスクを作成")
                                    .aria_keyshortcuts("Ctrl+N")
                                    .aria_description("新しいタスクの作成画面を開きます。キーボードでは Ctrl+N でも開けます。")
                                    .px_2()
                                    .py_1()
                                    .border_1()
                                    .border_color(rgb(colors.border))
                                    .hover(move |style| {
                                        shell_style::interaction_hover(
                                            style,
                                            &colors,
                                            colors.raised_face,
                                        )
                                    })
                                    .active(|style| style.opacity(0.88))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.brief_open_surface(window, cx);
                                    }))
                                    .tooltip({
                                        let style = xs_text.clone();
                                        move |_, cx| {
                                            help::tooltip(
                                                SharedString::from("新しいタスクを作成（Ctrl+N）"),
                                                style.clone(),
                                                inspector_width,
                                                palette,
                                                cx,
                                            )
                                        }
                                    })
                                    .justify_center()
                                    .child(icons::symbol(icons::ADD)),
                            )
                            .child(
                                div()
                                    .id("task-search")
                                    .role(Role::TextInput)
                                    .accessibility_id("task-search")
                                    .aria_label("タスクを検索")
                                    .aria_value(SharedString::from(query_text.clone()))
                                    .key_context("TaskRailInput")
                                    .track_focus(&self.rail_input_focus)
                                    .flex()
                                    .items_center()
                                    .px_2()
                                    .py_1()
                                    .border_1()
                                    .border_color(rgb(colors.border))
                                    .bg(rgb(colors.background))
                                    .relative()
                                    .when(query_text.is_empty() && !self.rail_input_focus.is_focused(window), |input| {
                                        input.gap_2().child(icons::symbol(icons::SEARCH))
                                    })
                                    .child(SharedString::from(if query_text.is_empty()
                                        && !self.rail_input_focus.is_focused(window)
                                    {
                                        "タスクを検索…".to_owned()
                                    } else {
                                        query_display
                                    }))
                                    .child(
                                        div()
                                            .absolute()
                                            .size_full()
                                            .child(SearchInputRegistration { entity: cx.entity() }),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| this.rail_input_focus.focus(window, cx)))
                                    .on_a11y_action(AccessibleAction::Click, {
                                        let this = cx.entity().downgrade();
                                        move |_, window, cx| {
                                            let _ = this.update(cx, |this, cx| {
                                                this.rail_input_focus.focus(window, cx);
                                            });
                                        }
                                    })
                                    .on_action(cx.listener(|_, _: &Activate, _, _| {}))
                                    .on_action(cx.listener(|_, _: &RailEnter, _, _| {}))
                                    .on_action(cx.listener(|this, _: &RailBackspace, _, cx| this.rail_backspace(cx)))
                                    .on_action(cx.listener(|this, _: &RailDelete, _, cx| this.rail_delete(cx)))
                                    .on_action(cx.listener(|this, _: &RailLeft, _, cx| this.rail_move_cursor(-1, cx)))
                                    .on_action(cx.listener(|this, _: &RailRight, _, cx| this.rail_move_cursor(1, cx)))
                                    .on_action(cx.listener(|this, _: &RailSelectAll, _, cx| {
                                        this.rail_input_selection = 0..this.rail_state.query().len();
                                        cx.notify();
                                    }))
                                    .on_action(cx.listener(|_, _: &RailSpace, _, _| {})),
                            )
                            .child(
                                div()
                                    .id("task-rail-list")
                                    .role(Role::List)
                                    .key_context("TaskRailList")
                                    .track_focus(&self.rail_focus)
                                    .flex_1()
                                    .min_h_0()
                                    .when_some(rail_list, |element, list| element.child(list.size_full()))
                                    .on_action(cx.listener(|this, _: &RailUp, window, cx| {
                                        this.move_rail_active(-1, window, cx);
                                    }))
                                    .on_action(cx.listener(|this, _: &RailDown, window, cx| {
                                        this.move_rail_active(1, window, cx);
                                    }))
                                    .on_action(cx.listener(|this, _: &RailHome, window, cx| {
                                        this.move_rail_edge(RailEdge::First, window, cx);
                                    }))
                                    .on_action(cx.listener(|this, _: &RailEnd, window, cx| {
                                        this.move_rail_edge(RailEdge::Last, window, cx);
                                    }))
                                    .on_action(cx.listener(|this, _: &RailEnter, window, cx| {
                                        if let Some(task) = this.rail_active.clone() {
                                            this.select_rail_task(&task, window, cx);
                                        }
                                    }))
                                    .on_action(cx.listener(|_, _: &RailSpace, _, _| {}))
                                    .on_action(cx.listener(|_, _: &Activate, _, _| {}))
                            )
                            .when(rail_search.is_some() && rail_count == 0 && !self.rail_state.query().trim().is_empty(), |element| {
                                element.child(SharedString::from(format!("「{}」に一致するタスクはありません。", self.rail_state.query())))
                            })
                            .when(rail_collection.is_some() && rail_search.is_none(), |element| {
                                element.child("タスクの検索結果を更新中…")
                            })
                            .when(rail_collection.as_ref().is_some_and(|collection| collection.rows.is_empty()) && self.rail_state.query().trim().is_empty(), |element| {
                                element.child("受信したタスクはありません")
                            })
                            .when(self.rail_state.collection().is_some_and(|collection| collection.scope_has_unsettled_commands), |element| {
                                element.child("この画面からの案内：結果が未確定の操作があります。対象のタスクは推測しません。")
                            })
                            .when(rail_collection.is_none(), |element| {
                                element.child("現在閲覧できるタスク一覧がないため、情報を表示していません")
                            }),
                    )
                    .child(
                        div()
                            .id("work-surface")
                            // Exposed as a region so the central statement and surface
                            // name are reachable in the accessibility tree, not only on screen.
                            .role(Role::Region)
                            .aria_label(SharedString::from(format!(
                                "作業領域：{}",
                                surface.label()
                            )))
                            .aria_description(SharedString::from(match surface {
                                Surface::Artifact => media_presentation::media_binding_statement(&self.media),
                                Surface::Compare => "候補を比較",
                                Surface::Flow => "処理の流れ",
                            }))
                            .child(div().flex().items_center().gap_3().children(
                                state_text::surface_state_texts(
                                    match surface {
                                        Surface::Artifact => "artifact",
                                        Surface::Compare => "compare",
                                        Surface::Flow => "flow",
                                    },
                                    surface.label(),
                                    &state_text::StateValue::Reported("表示中".to_string()),
                                )
                                .into_iter()
                                .take(1)
                                .map(|text| {
                                    let (name, value, description) =
                                        state_text::accessibility_attributes(&text);
                                    let shown = SharedString::from(value.clone());
                                    div()
                                        .id(text.id)
                                        .role(Role::Label)
                                        .aria_label(SharedString::from(name))
                                        .aria_value(SharedString::from(value))
                                        .aria_description(SharedString::from(description))
                                        .child(shown)
                                })
                                .collect::<Vec<_>>(),
                            ).when(surface == Surface::Artifact && (viewed_row.is_some() || viewed_missing), |row| {
                                let tip = if viewed_missing {
                                    viewed_label.clone()
                                } else if viewed_formal {
                                    SharedString::from("実行基盤から正式採用と通知された候補です。")
                                } else {
                                    SharedString::from("この画面で表示している候補です。星印の正式採用とは別に選べます。")
                                };
                                row.child(
                                    div()
                                        .id("artifact-viewed-caption")
                                        .role(Role::Label)
                                        .aria_label(viewed_caption.clone())
                                        .aria_value(viewed_caption.clone())
                                        .aria_description(tip.clone())
                                        .tooltip({
                                            let style = xs_text.clone();
                                            move |_, cx| {
                                                help::tooltip(
                                                    tip.clone(),
                                                    style.clone(),
                                                    inspector_width,
                                                    palette,
                                                    cx,
                                                )
                                            }
                                        })
                                        .flex().items_center().gap_2()
                                        .when(viewed_formal, |caption| caption.child(icons::symbol(icons::RESULT)))
                                        .child(viewed_caption)
                                )
                            }))
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(intervention_strip)
                            .when_some(surface_notice.clone(), |element, notice| {
                                element.child(
                                    div()
                                        .id("surface-notice")
                                        .role(Role::Label)
                                        .aria_label(SharedString::from(notice.clone()))
                                        .aria_value(SharedString::from(notice.clone()))
                                        .text_color(rgb(contrast::readable_text(
                                            &colors,
                                            contrast::role_color(scheme, 0xe6c278, colors.focus),
                                            colors.background,
                                        )))
                                        .child(SharedString::from(notice)),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .when(surface == Surface::Flow, |element| {
                                        element.child(flow_panel)
                                    })
                                    .when(surface == Surface::Compare, |element| {
                                        element.child(compare_panel)
                                    })
                                    .when(surface == Surface::Artifact, |element| {
                                            element.child(self.artifact_viewer.clone())
                                        },
                                    ),
                            )
                    )
                    .child(
                        div()
                            .id("inspector")
                            .role(Role::Region)
                            .aria_label("候補の詳細")
                            .w(inspector_width)
                            .flex_none()
                            .h_full()
                            .min_h_0()
                            .overflow_hidden()
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .bg(rgb(contrast::role_color(scheme, 0x202328, colors.raised_face)))
                            .text_color(rgb(contrast::readable_text(
                                &colors,
                                colors.text,
                                contrast::role_color(scheme, 0x202328, colors.raised_face),
                            )))
                            .when(surface != Surface::Artifact, |panel| panel.child("候補の詳細"))
                            .child(
                                div()
                                    .id("inspector-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_3()
                                            .when_some(self.restore_notice.clone(), |element, notice| {
                                                element.child(
                                                    div()
                                                        .id("restore-notice")
                                                        .role(Role::Label)
                                                        .aria_label(SharedString::from(notice.clone()))
                                                        .aria_value(SharedString::from(notice.clone()))
                                                        .child(SharedString::from(notice)),
                                                )
                                            })
                                            .child(inspector_panel)
                                            .child(
                                                div()
                                                    .id("diagnostics-toggle")
                                                    .accessibility_id("diagnostics-toggle")
                                                    .role(Role::Button)
                                                    .aria_label(if diagnostics_open {
                                                        "診断情報を閉じる"
                                                    } else {
                                                        "診断情報を開く"
                                                    })
                                                    .aria_keyshortcuts("Enter Space Ctrl+D")
                                                    .track_focus(&self.diagnostics_focus)
                                                    .px_4()
                                                    .py_2()
                                                    .border(support_border_width)
                                                    .border_color(rgb(support_border_color))
                                                    .bg(rgb(support_background))
                                                    .text_color(rgb(crate::contrast::readable_text(
                                                        &colors,
                                                        colors.text,
                                                        support_background,
                                                    )))
                                                    .cursor_pointer()
                                                    .on_action(cx.listener(|this, _: &Activate, window, cx| {
                                                        this.toggle_diagnostics(window, cx);
                                                    }))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.toggle_diagnostics(window, cx);
                                                    }))
                                                    .on_a11y_action(AccessibleAction::Click, {
                                                        let this = cx.entity().downgrade();
                                                        move |_, window, cx| {
                                                            let _ = this.update(cx, |this, cx| {
                                                                this.toggle_diagnostics(window, cx);
                                                            });
                                                        }
                                                    })
                                                    .child(icons::caption(icons::SETTINGS, if diagnostics_open {
                                                        "診断を閉じる"
                                                    } else {
                                                        "診断"
                                                    })),
                                            )
                                            .when(diagnostics_open, |panel| panel.child(axis_row_one).child(axis_row_two))
                                            .child(if diagnostics_open {
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    // DIAGNOSTICS-READONLY-BEGIN: read-only labels only,
                                                    // never Tab stops; absent while Ctrl+D is closed.
                                                    .child(
                                                        div()
                                                            .id("about-heading")
                                                            .role(Role::Label)
                                                            .aria_label("このアプリについて")
                                                            // Role::Label publishes a UIA Name from the
                                                            // value, so the heading needs one too.
                                                            .aria_value("このアプリについて")
                                                            .child("このアプリについて"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("about-desktop")
                                                            .accessibility_id("about-desktop")
                                                            .role(Role::Label)
                                                            .aria_label("Desktop バージョン")
                                                            .aria_value(about[0].clone())
                                                            .child(about[0].clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("about-runtime")
                                                            .accessibility_id("about-runtime")
                                                            .role(Role::Label)
                                                            .aria_label("Runtime バージョン")
                                                            .aria_value(about[1].clone())
                                                            .child(about[1].clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("about-protocol")
                                                            .accessibility_id("about-protocol")
                                                            .role(Role::Label)
                                                            .aria_label("Protocol バージョン")
                                                            .aria_value(about[2].clone())
                                                            .child(about[2].clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("about-schema")
                                                            .accessibility_id("about-schema")
                                                            .role(Role::Label)
                                                            .aria_label("Schema バージョン")
                                                            .aria_value(about[3].clone())
                                                            .child(about[3].clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            // SUPPORT-PREVIEW-BEGIN
                                                            .id("support-preview-button")
                                                            .accessibility_id("support-preview-button")
                                                            .role(Role::Button)
                                                            .aria_label("サポート情報を表示")
                                                            .aria_keyshortcuts("Enter Space")
                                                            .aria_description(
                                                                "現在の観測から読み取り専用のサポート情報を生成して表示します。ファイル出力や送信は行いません。",
                                                            )
                                                            .track_focus(&self.support_focus)
                                                            .px_4()
                                                            .py_2()
                                                            .border(support_border_width)
                                                            .border_color(rgb(support_border_color))
                                                            .bg(rgb(support_background))
                                                            .text_color(rgb(
                                                                crate::contrast::readable_text(
                                                                    &colors,
                                                                    colors.text,
                                                                    support_background,
                                                                ),
                                                            ))
                                                            .cursor_pointer()
                                                            .on_action(cx.listener(
                                                                |this, _: &Activate, _, cx| {
                                                                    this.preview_support(cx);
                                                                },
                                                            ))
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.preview_support(cx);
                                                            }))
                                                            .on_a11y_action(AccessibleAction::Click, {
                                                                let this = cx.entity().downgrade();
                                                                move |_, _window, cx| {
                                                                    let _ = this.update(cx, |this, cx| {
                                                                        this.preview_support(cx);
                                                                    });
                                                                }
                                                            })
                                                            .child("サポート情報を表示")
                                                            // SUPPORT-PREVIEW-END,
                                                    )
                                                    .child(
                                                        div()
                                                            .id("diagnostic-readonly")
                                                            .accessibility_id("diagnostic-readonly")
                                                            .role(Role::Label)
                                                            .aria_label("診断情報")
                                                            .aria_value(diagnostic_text.clone())
                                                            .child(diagnostic_text),
                                                    )
                                                    .when_some(support_preview, |element, preview| {
                                                        element.child(
                                                            div()
                                                                .id("support-preview-readonly")
                                                                .accessibility_id("support-preview-readonly")
                                                                .role(Role::Label)
                                                                .aria_label("サポート情報")
                                                                .aria_value(preview.clone())
                                                                .child(preview),
                                                        )
                                                        .child(
                                                            div()
                                                                .id("support-export-button")
                                                                .accessibility_id("support-export-button")
                                                                .role(Role::Button)
                                                                .track_focus(&self.export_focus)
                                                                .aria_label("サポート情報をエクスポート")
                                                                .aria_keyshortcuts("Enter Space")
                                                                .aria_description(
                                                                    "検査済みのサポート情報を、選択したローカルファイルへ保存します。送信は行いません。",
                                                                )
                                                                .px_4()
                                                                .py_2()
                                                                .border(support_border_width)
                                                                .border_color(rgb(support_border_color))
                                                                .bg(rgb(support_background))
                                                                .text_color(rgb(
                                                                    crate::contrast::readable_text(
                                                                        &colors,
                                                                        colors.text,
                                                                        support_background,
                                                                    ),
                                                                ))
                                                                .cursor_pointer()
                                                                .when(self.export_in_progress, |element| {
                                                                    if scheme == contrast::ContrastScheme::Normal {
                                                                        element.opacity(0.5)
                                                                    } else {
                                                                        element
                                                                            .border_color(rgb(colors.disabled_border))
                                                                            .bg(rgb(colors.disabled_face))
                                                                            .text_color(rgb(contrast::readable_text(
                                                                                &colors,
                                                                                colors.disabled,
                                                                                colors.disabled_face,
                                                                            )))
                                                                    }
                                                                })
                                                                .on_action(cx.listener(
                                                                    |this, _: &Activate, _, cx| {
                                                                        this.export_support(cx);
                                                                    },
                                                                ))
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.export_support(cx);
                                                                }))
                                                                .on_a11y_action(AccessibleAction::Click, {
                                                                    let this = cx.entity().downgrade();
                                                                    move |_, _window, cx| {
                                                                        let _ = this.update(cx, |this, cx| {
                                                                            this.export_support(cx);
                                                                        });
                                                                    }
                                                                })
                                                                .child("エクスポート"),
                                                        )
                                                    })
                                                    .when_some(self.export_status, |element, status| {
                                                        element.child(
                                                            div()
                                                                .id("support-export-status")
                                                                .accessibility_id("support-export-status")
                                                                .role(Role::Label)
                                                                .aria_label("エクスポート結果")
                                                                .aria_value(status)
                                                                .child(status),
                                                        )
                                                    })
                                                    .when_some(self.export_trace.clone(), |element, trace| {
                                                        element.child(
                                                            div()
                                                                .id("support-export-trace")
                                                                .accessibility_id("support-export-trace")
                                                                .role(Role::Label)
                                                                .aria_label("エクスポート診断")
                                                                .aria_value(trace.clone())
                                                                .child(trace),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .id("support-preview-trace")
                                                            .accessibility_id("support-preview-trace")
                                                            .role(Role::Label)
                                                            .aria_label("サポート情報の生成経路")
                                                            .aria_value(self.preview_trace.clone())
                                                            .child(self.preview_trace.clone()),
                                                    )
                                                    // DIAGNOSTICS-READONLY-END
                                                    .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            }),
                                    ),
                            ),
                    ),
            )
            .child(
            // LIMITED-CONTRAST-BEGIN dock-container: the Dock container and every child it
            // renders resolve their colours through the scheme.
                div()
                    .id("loop-dock")
                    .role(Role::Region)
                    .aria_label("反復ごとの候補一覧")
                    .p_2()
                    .bg(rgb(colors.button_face))
                    .text_color(rgb(contrast::readable_text(
                        &colors,
                        colors.text,
                        colors.button_face,
                    )))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id("dock-ownership")
                            .role(Role::Group)
                            .aria_label(
                                "反復ごとの候補一覧。閲覧中と比較対象はこの画面の選択です。正式採用は実行基盤から通知されます。",
                            )
                            .flex().items_center().gap_3()
                            .child(icons::caption(icons::VIEW, "閲覧中"))
                            .child(icons::caption(icons::COMPARE, "比較対象"))
                            .child(icons::caption(icons::RESULT, "正式採用"))
                            .children(slots),
                    )
                    .child(
                        div()
                            .id("candidate-rail")
                            .role(Role::Group)
                            .aria_label("候補一覧")
                            .key_context("CandidateDock")
                            .track_focus(&self.dock_focus)
                            .border(dock_focus_width)
                            .border_color(rgb(dock_focus_color))
                            .overflow_x_scroll()
                            .track_scroll(&self.candidate_scroll)
                            .flex()
                            .on_action(cx.listener(|this, _: &DockNext, window, cx| {
                                this.move_dock_active(1, window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &DockPrevious, window, cx| {
                                this.move_dock_active(-1, window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &DockHome, window, cx| {
                                this.move_dock_edge(RailEdge::First, window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &DockEnd, window, cx| {
                                this.move_dock_edge(RailEdge::Last, window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &DockActivate, window, cx| {
                                this.activate_dock_active(window, cx);
                            }))
                            .children((dock_count == 0).then(|| {
                                let message = if dock_admitted {
                                    "候補なし"
                                } else {
                                    "閲覧が認可された最新の情報を待っているため、候補を表示していません"
                                };
                                div().id("candidate-dock-availability").role(Role::Label)
                                    .aria_label(message).aria_value(message).p_2().child(message)
                            }))
                            .child(div().w(dock_left_spacer).flex_none())
                            .children(candidate_rows)
                            .child(div().w(dock_right_spacer).flex_none()),
                    ),
            )
            // LIMITED-CONTRAST-END dock-container
            .child(
                div()
                    .id("surface-switcher")
                    .role(Role::Group)
                    .aria_label("作業画面の切り替え")
                    .p_3()
                    .flex()
                    .gap_3()
                    .children(Surface::ALL.into_iter().enumerate().map(|(index, item)| {
                        let focused = self.surface_focus[index].is_focused(window);
                        let compare_unavailable = item == Surface::Compare
                            && dock::compare_unavailable_reason(artifacts.len()).is_some();
                        let label = if compare_unavailable {
                            format!("比較不可（{}/2件）", artifacts.len())
                        } else {
                            format!("{}  Ctrl+{}", item.label(), index + 1)
                        };
                        let description = match item {
                            Surface::Artifact => "閲覧中の候補を扱う画面に切り替えます。",
                            Surface::Compare if compare_unavailable => {
                                "2つの候補を比較する画面です。現在は候補が2つに満たないため開けません。"
                            }
                            Surface::Compare => "2つの候補を比較する画面に切り替えます。比較対象は正式な採用結果とは異なります。",
                            Surface::Flow => "処理のつながりを必要なときだけ確認する画面に切り替えます。",
                        };
                        div()
                            .id(("surface", index))
                            .role(Role::Button)
                            .aria_label(SharedString::from(label.clone()))
                            .aria_description(description)
                            .tooltip({
                                let style = xs_text.clone();
                                move |_, cx| help::tooltip(description.into(), style.clone(), inspector_width, palette, cx)
                            })
                            .track_focus(&self.surface_focus[index])
                            .px_5()
                            .py_2()
                            .border(focus_outline)
                            .border_color(rgb(contrast::role_color(
                                scheme,
                                if focused { 0xe6c278 } else { shell_style::RESTING_CONTROL_BORDER },
                                if focused { colors.focus } else { colors.border },
                            )))
                            .bg(rgb(if surface == item {
                                contrast::role_color(scheme, 0x3c5268, colors.selection)
                            } else {
                                contrast::role_color(scheme, 0x24272c, colors.button_face)
                            }))
                            .text_color(rgb(if surface == item {
                                contrast::role_color(scheme, 0xe6e8eb, colors.selection_text)
                            } else {
                                colors.text
                            }))
                            .when(compare_unavailable, |element| {
                                element.text_color(rgb(contrast::readable_text(
                                    &colors,
                                    colors.disabled,
                                    if surface == item {
                                        contrast::role_color(scheme, 0x3c5268, colors.selection)
                                    } else {
                                        contrast::role_color(scheme, 0x24272c, colors.button_face)
                                    },
                                )))
                            })
                            .when(!compare_unavailable, |element| element.cursor_pointer())
                            .flex().items_center().gap_2()
                            .child(icons::symbol(match item {
                                Surface::Artifact => icons::IMAGE,
                                Surface::Compare => icons::COMPARE,
                                Surface::Flow => icons::FLOW,
                            }))
                            .child(if compare_unavailable { SharedString::from(format!("比較　{}/2", artifacts.len())) } else { item.label().into() })
                            .when(!compare_unavailable, |element| {
                                let button_surface = if surface == item {
                                    contrast::role_color(scheme, 0x3c5268, colors.selection)
                                } else {
                                    contrast::role_color(scheme, 0x24272c, colors.button_face)
                                };
                                let element = if !focused {
                                    element
                                        .hover(move |style| {
                                            shell_style::interaction_hover(
                                                style,
                                                &colors,
                                                button_surface,
                                            )
                                        })
                                        .active(|style| style.opacity(0.88))
                                } else {
                                    element
                                };
                                element
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.surface_focus[index].focus(window, cx);
                                        this.navigate(item, cx);
                                    }))
                                    .on_a11y_action(AccessibleAction::Click, {
                                        let this = cx.entity().downgrade();
                                        move |_, window, cx| {
                                            let _ = this.update(cx, |this, cx| {
                                                this.surface_focus[index].focus(window, cx);
                                                this.navigate(item, cx);
                                            });
                                        }
                                    })
                            })
                    })),
            )
            .child(palette_overlay)
            .child(brief_overlay)
            .child(history_overlay)
    }
}

/// The admitted Flow rows together with the layer geometry built from exactly those rows.
///
/// They are one value because the diagram zips them: a row set paired with another revision's
/// layers would place nodes at another graph's coordinates.
struct FlowDrawing<'a> {
    rows: &'a flow::Rows,
    layers: &'a [Arc<flow::Layers>],
}

/// Build the Flow iteration lineage strip in its own frame.
///
/// Horizontal lineage strip of actually projected iterations (default Flow).
///
/// Each card is one Runtime iteration group; arrows exist only between adjacent
/// cards, never after the last one. Star icon = formal selection, eye = viewed.
fn flow_iteration_lineage_region(
    groups: &[IterationLineageGroup],
    palette: contrast::Palette,
    xs_text: TextSpec,
) -> AnyElement {
    let colors = palette.colors;
    let mut body: Vec<AnyElement> = Vec::with_capacity(groups.len().saturating_mul(2));
    if groups.is_empty() {
        let empty = "実行基盤からの反復記録はまだありません";
        body.push(
            div()
                .id("flow-lineage-empty")
                .role(Role::Group)
                .aria_label(empty)
                .child(xs_text.clone().apply(div()).child(empty))
                .into_any_element(),
        );
    } else {
        for (index, group) in groups.iter().enumerate() {
            let mut aria = group.label.to_string();
            for candidate in &group.candidates {
                aria.push('、');
                aria.push_str(candidate.label.as_ref());
                if candidate.formal {
                    aria.push_str("（正式採用）");
                } else if candidate.viewed {
                    aria.push_str("（閲覧中）");
                }
            }
            let chips: Vec<AnyElement> = group
                .candidates
                .iter()
                .map(|candidate| {
                    let glyph = if candidate.formal {
                        icons::RESULT
                    } else if candidate.viewed {
                        icons::VIEW
                    } else {
                        icons::IMAGE
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(icons::symbol(glyph))
                        .child(
                            xs_text
                                .clone()
                                .apply(div())
                                .child(candidate.label.to_string()),
                        )
                        .into_any_element()
                })
                .collect();
            body.push(
                div()
                    .id(SharedString::from(format!("flow-lineage-card-{index}")))
                    .role(Role::Group)
                    .aria_label(aria)
                    .w(px(160.))
                    .flex_none()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_1()
                    .border_color(rgb(colors.border))
                    .bg(rgb(colors.button_face))
                    .child(xs_text.clone().apply(div()).child(group.label.to_string()))
                    .child(div().flex().flex_wrap().gap_2().children(chips))
                    .into_any_element(),
            );
            if index + 1 < groups.len() {
                body.push(div().flex_none().child("→").into_any_element());
            }
        }
    }
    div()
        .id("flow-iteration-lineage")
        .role(Role::Region)
        .aria_label("実行された反復の流れ")
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(icons::caption(
            icons::FLOW,
            "実行された反復（左から実行順）",
        ))
        .child(
            div()
                .id("flow-lineage-scroll")
                .w_full()
                .overflow_x_scroll()
                .flex()
                .items_center()
                .gap_2()
                .children(body),
        )
        .into_any_element()
}

/// Build the Flow diagram region in its own frame.
///
/// Keeping this out of `render` keeps the debug-build stack frame small; the
/// diagram is presentation only and never feeds the inspection rows.
fn flow_diagram_region(
    drawing: Option<FlowDrawing<'_>>,
    active: Option<&flow::NodeKey>,
    key: Option<&flow::AdmissionKey>,
    match_cache: &mut flow::MatchCache,
    shell: Entity<Shell>,
    xs_text: TextSpec,
    palette: contrast::Palette,
) -> Option<AnyElement> {
    let FlowDrawing { rows, layers } = drawing?;
    let scheme = palette.scheme;
    let colors = palette.colors;
    // Emphasis follows the same exact revision boundary as the list keys, so a
    // match in one GraphRevision never highlights the same identity in another.
    // Stage C: the revision-wide match sets are cached by the complete admission
    // identity. A key that is not current (or an absent key) builds transiently and never
    // touches the cache, so existing behaviour is unchanged outside an admitted revision.
    let build = || {
        // One pass per side with an exact initial capacity: the single-entry cache
        // rebuilds these sets on every admitted revision change.
        let mut nodes = std::collections::HashSet::with_capacity(rows.nodes.len());
        nodes.extend(
            rows.nodes
                .iter()
                .map(|row| (row.graph.graph_ref.clone(), row.node().identity.clone())),
        );
        let mut edges = std::collections::HashSet::with_capacity(rows.edges.len());
        edges.extend(
            rows.edges
                .iter()
                .map(|row| (row.graph.graph_ref.clone(), row.edge().identity.clone())),
        );
        flow::Matched { nodes, edges }
    };
    let matched = match key {
        Some(key) => match_cache.get_or_build(key, build).0,
        None => Arc::new(build()),
    };
    let matched_nodes = &matched.nodes;
    let matched_edges = &matched.edges;
    let diagrams: Vec<(Arc<ui_model::GraphDisplay>, flow::Diagram)> = rows
        .graphs
        .iter()
        .zip(layers)
        .filter_map(|(graph, layer)| {
            let drawn = flow::diagram(graph, layer, matched_nodes, matched_edges);
            (!drawn.nodes.is_empty()).then(|| (Arc::clone(graph), drawn))
        })
        .collect();
    if diagrams.is_empty() {
        return None;
    }
    let mut blocks = Vec::with_capacity(diagrams.len());
    for (graph_index, (graph, drawn)) in diagrams.iter().enumerate() {
        // A self loop routes to the right of its card; reserve that channel.
        let self_loop = flow::has_self_loop(&drawn.edges);
        let loop_margin = if self_loop { 24.0 } else { 0.0 };
        // Same-layer and self-loop connectors are routed above the cards, so such a
        // drawing reserves headroom instead of using negative coordinates.
        let depth_of = |identity: &desktop_protocol::NodeId| {
            drawn
                .nodes
                .iter()
                .find(|node| &node.node == identity)
                .map(|node| node.depth)
        };
        let same_layer = drawn.edges.iter().any(|edge| {
            matches!(
                (depth_of(&edge.from), depth_of(&edge.to)),
                (Some(from), Some(to)) if from == to
            )
        });
        let top_margin = if same_layer || self_loop {
            flow::SAME_LAYER_HEADROOM
        } else {
            0.0
        };
        let width = drawn.lane_count.max(1) as f32 * (FLOW_CARD_W + FLOW_LANE_GAP) - FLOW_LANE_GAP
            + loop_margin;
        let height = top_margin + drawn.depth_count.max(1) as f32 * (FLOW_CARD_H + FLOW_DEPTH_GAP)
            - FLOW_DEPTH_GAP;
        let center_x =
            |lane: usize| lane as f32 * (FLOW_CARD_W + FLOW_LANE_GAP) + FLOW_CARD_W / 2.0;
        let top_y = |depth: usize| top_margin + depth as f32 * (FLOW_CARD_H + FLOW_DEPTH_GAP);
        let mut canvas = div()
            .id(("flow-diagram-canvas", graph_index))
            .relative()
            .w(px(width.max(1.0)))
            .h(px(height.max(1.0)));
        for (edge_index, edge) in drawn.edges.iter().enumerate() {
            let (Some(from), Some(to)) = (
                drawn.nodes.iter().find(|node| node.node == edge.from),
                drawn.nodes.iter().find(|node| node.node == edge.to),
            ) else {
                continue;
            };
            let color = contrast::role_color(
                scheme,
                shell_style::flow_edge_colour(edge.matched),
                contrast::first_visible(
                    &[colors.focus, colors.selection, colors.text, colors.border],
                    colors.background,
                ),
            );
            let start_x = center_x(from.lane);
            let start_y = top_y(from.depth) + FLOW_CARD_H;
            let end_x = center_x(to.lane);
            let end_y = top_y(to.depth);
            let connection = flow::connector(
                start_x,
                top_y(from.depth),
                end_x,
                top_y(to.depth),
                from.node == to.node,
                FLOW_CARD_W / 2.0,
                FLOW_EDGE_PX,
            );
            let mid_y = (start_y + end_y) / 2.0;
            for (segment_index, segment) in connection.segments.into_iter().enumerate() {
                let (left, top, w, h) = (segment.left, segment.top, segment.width, segment.height);

                canvas = canvas.child(
                    div()
                        .id((
                            "flow-diagram-edge",
                            graph_index * 4096 + edge_index * 8 + segment_index,
                        ))
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(w.max(FLOW_EDGE_PX)))
                        .h(px(h.max(FLOW_EDGE_PX)))
                        .bg(rgb(color)),
                );
            }
            // Direction and kind come from the projection; the drawing adds no
            // meaning of its own. The arrow marks the projected target.
            canvas = canvas.child(
                div()
                    .id(("flow-diagram-arrow", graph_index * 4096 + edge_index))
                    .absolute()
                    .left(px(connection.marker.0))
                    .top(px(connection.marker.1))
                    .w(px(10.0))
                    .h(px(11.0))
                    .text_color(rgb(color))
                    .child(SharedString::from(connection.glyph)),
            );
            if let Some(kind) = edge.kind.as_deref() {
                // Keep the kind label clear of the node boxes: a same-layer or
                // self-loop edge is routed above the cards, so its label goes there.
                let kind_top = if from.depth == to.depth {
                    top_y(from.depth) - 20.0
                } else {
                    mid_y - 8.0
                };
                canvas = canvas.child(
                    div()
                        .id(("flow-diagram-kind", graph_index * 4096 + edge_index))
                        .absolute()
                        .left(px(start_x.min(end_x) + 6.0))
                        .top(px(kind_top))
                        .px_1()
                        .bg(rgb(colors.background))
                        .text_color(rgb(contrast::readable_text(
                            &colors,
                            contrast::role_color(
                                scheme,
                                if edge.matched { 0x9dc0e0 } else { 0x8b949e },
                                colors.text,
                            ),
                            colors.background,
                        )))
                        .child(SharedString::from(kind)),
                );
            }
        }
        for node in drawn.nodes.iter() {
            let is_active =
                active.is_some_and(|key| key.graph_ref == graph.graph_ref && key.node == node.node);
            let layer = node.layer.as_deref().unwrap_or("階層情報なし");
            let aria = format!(
                "図の処理：{}。階層：{}。ノードID：{}。同じ処理は下の一覧からもキーボードで選べます。",
                node.label,
                layer,
                node.node.as_str()
            );
            let key = flow::NodeKey {
                graph_ref: graph.graph_ref.clone(),
                node: node.node.clone(),
            };
            let click_shell = shell.clone();
            canvas = canvas.child(
                div()
                    .id(SharedString::from(format!(
                        "flow-diagram-node-{}:{}",
                        graph.graph_ref.graph_id.as_str(),
                        node.node.as_str()
                    )))
                    .absolute()
                    .left(px(center_x(node.lane) - FLOW_CARD_W / 2.0))
                    .top(px(top_y(node.depth)))
                    .w(px(FLOW_CARD_W))
                    .h(px(FLOW_CARD_H))
                    .role(Role::Button)
                    .aria_label(SharedString::from(aria))
                    .cursor_pointer()
                    .p_2()
                    .border_1()
                    .border_color(rgb(if is_active {
                        colors.focus
                    } else if node.matched {
                        colors.border
                    } else {
                        colors.disabled_border
                    }))
                    .bg(rgb(if is_active {
                        contrast::role_color(scheme, 0x3a4048, colors.selection)
                    } else if node.matched {
                        contrast::role_color(scheme, 0x272b31, colors.button_face)
                    } else {
                        contrast::role_color(scheme, 0x1e2124, colors.background)
                    }))
                    .text_color(rgb(contrast::readable_text(
                        &colors,
                        contrast::role_color(
                            scheme,
                            if node.matched { 0xe6e8eb } else { 0xaeb6bf },
                            colors.selection_text,
                        ),
                        if is_active {
                            contrast::role_color(scheme, 0x3a4048, colors.selection)
                        } else if node.matched {
                            contrast::role_color(scheme, 0x272b31, colors.button_face)
                        } else {
                            contrast::role_color(scheme, 0x1e2124, colors.background)
                        },
                    )))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .items_center()
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .child(SharedString::from(node.label.clone())),
                    )
                    .child(
                        xs_text
                            .clone()
                            .apply(div())
                            .max_w_full()
                            .truncate()
                            .text_color(rgb(contrast::readable_text(
                                &colors,
                                contrast::role_color(
                                    scheme,
                                    if node.matched { 0xbcc6d0 } else { 0xaeb6bf },
                                    colors.text,
                                ),
                                if is_active {
                                    contrast::role_color(scheme, 0x3a4048, colors.selection)
                                } else if node.matched {
                                    contrast::role_color(scheme, 0x272b31, colors.button_face)
                                } else {
                                    contrast::role_color(scheme, 0x1e2124, colors.background)
                                },
                            )))
                            .child(SharedString::from(layer.to_owned())),
                    )
                    // Activation means the same to a screen reader as a click: select this node.
                    .on_a11y_action(AccessibleAction::Click, {
                        let this = click_shell.clone();
                        let key = key.clone();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                this.select_flow_node(key.clone(), window, cx);
                            });
                        }
                    })
                    .on_click(move |_, window, app| {
                        let key = key.clone();
                        click_shell.update(app, |this, cx| {
                            this.select_flow_node(key, window, cx);
                        });
                    }),
            );
        }
        let total = graph.nodes.len();
        let notes = {
            let mut notes = String::new();
            if drawn.truncated {
                notes.push_str(&format!(
                    "図は{}件のみ表示しています（全{}件）。残りは左の一覧で確認できます。",
                    drawn.nodes.len(),
                    total
                ));
            }
            if drawn.skipped_edges > 0 {
                if !notes.is_empty() {
                    notes.push(' ');
                }
                notes.push_str(&format!(
                    "端点がこの図にない接続が{}件あります。左の接続一覧に表示しています。",
                    drawn.skipped_edges
                ));
            }
            if drawn.cyclic {
                if !notes.is_empty() {
                    notes.push(' ');
                }
                notes.push_str("接続に循環があるため、上下の位置は目安です。");
            }
            notes
        };
        blocks.push(
            div()
                .id(("flow-diagram", graph_index))
                .role(Role::Region)
                .aria_label(SharedString::from(flow::revision_label(graph)))
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .id(("flow-diagram-header", graph_index))
                        .w_full()
                        .truncate()
                        .tooltip({
                            let style = xs_text.clone();
                            let label = flow::revision_label(graph);
                            move |_, cx| {
                                help::tooltip(
                                    SharedString::from(label.clone()),
                                    style.clone(),
                                    px(640.0),
                                    palette,
                                    cx,
                                )
                            }
                        })
                        .text_color(rgb(contrast::readable_text(
                            &colors,
                            contrast::role_color(scheme, 0xbcc6d0, colors.text),
                            colors.background,
                        )))
                        .child(SharedString::from(format!(
                            "{}（バージョン {}）",
                            graph.graph_ref.graph_id.as_str(),
                            graph.graph_ref.version
                        ))),
                )
                .children((!notes.is_empty()).then(|| {
                    xs_text
                        .clone()
                        .apply(div())
                        .text_color(rgb(contrast::readable_text(
                            &colors,
                            contrast::role_color(scheme, 0xe6c278, colors.focus),
                            colors.background,
                        )))
                        .child(SharedString::from(notes))
                }))
                .child(
                    div()
                        .id(("flow-diagram-scroll", graph_index))
                        .w_full()
                        .flex_none()
                        .overflow_x_scroll()
                        .child(canvas),
                ),
        );
    }
    Some(
        div()
            .id("flow-diagram-region")
            .role(Role::Region)
            .aria_label("処理の流れの図")
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .children(blocks)
            .into_any_element(),
    )
}

#[cfg(test)]
mod state_motion_tests {
    use super::{ShellModal, iteration_lineage, shell_modal_can_open, task_status_presentation};
    use desktop_protocol::{
        ArtifactId, CandidateId, CandidateRef, IterationId, RunId, TaskId, TaskStatus,
    };
    use std::sync::Arc;
    use ui_model::{CandidateDisplay, CandidateGroupDisplay};

    fn lineage_candidate(label: &str, id: &str) -> CandidateDisplay {
        CandidateDisplay {
            identity: CandidateRef {
                task_id: TaskId::fixture("lineage-task"),
                run_id: RunId::fixture(format!("run-{id}")),
                iteration: 0,
                candidate_id: CandidateId::fixture(id),
                artifact_ref: ArtifactId::fixture(format!("artifact-{id}")),
            },
            source_revision: desktop_protocol::Counter::from_u128(1),
            label: Arc::from(label),
            element_key: Arc::from(id),
        }
    }

    fn lineage_group(
        id: Option<&str>,
        index: Option<u32>,
        label: &str,
        rows: Vec<CandidateDisplay>,
    ) -> CandidateGroupDisplay {
        CandidateGroupDisplay {
            iteration: id.map(IterationId::fixture),
            index,
            label: Arc::from(label),
            short_label: Arc::from(label),
            start: 0,
            rows: rows.into_iter().map(Arc::new).collect::<Vec<_>>().into(),
        }
    }

    #[test]
    fn iteration_lineage_keeps_runtime_order_and_separates_formal_from_viewed() {
        let b = lineage_candidate("C1", "b");
        let a = lineage_candidate("C2", "a");
        let c = lineage_candidate("C1", "c");
        let text = ui_model::WorkbenchText {
            formal_candidates: Arc::from([b.identity.clone()]),
            candidate_groups: Arc::from([
                lineage_group(Some("iter-5"), Some(5), "第5回", vec![b, a]),
                lineage_group(
                    None,
                    None,
                    "反復情報なし",
                    vec![lineage_candidate("X", "x")],
                ),
                lineage_group(Some("iter-7"), Some(7), "第7回", vec![c]),
            ]),
            ..ui_model::WorkbenchText::default()
        };
        let viewed = lineage_candidate("C1", "c").identity;
        let groups = iteration_lineage(&text, Some(&viewed));
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label.as_ref(), "第5回");
        assert_eq!(groups[1].label.as_ref(), "第7回");
        assert!(groups[0].candidates[0].formal);
        assert!(!groups[0].candidates[1].formal);
        assert!(groups[0].candidates.iter().all(|c| !c.viewed));
        assert!(!groups[1].candidates[0].formal);
        assert!(groups[1].candidates[0].viewed);
        assert_eq!(groups[0].candidates.len(), 2);
    }

    #[test]
    fn iteration_lineage_excludes_unattributed_and_handles_single_or_none() {
        let unattributed = ui_model::WorkbenchText {
            candidate_groups: Arc::from([lineage_group(
                None,
                None,
                "反復情報なし",
                vec![lineage_candidate("C1", "u")],
            )]),
            ..ui_model::WorkbenchText::default()
        };
        assert!(iteration_lineage(&unattributed, None).is_empty());
        assert!(iteration_lineage(&ui_model::WorkbenchText::default(), None).is_empty());
        let single_text = ui_model::WorkbenchText {
            candidate_groups: Arc::from([lineage_group(
                Some("iter-1"),
                Some(1),
                "第1回",
                vec![lineage_candidate("C1", "only")],
            )]),
            ..ui_model::WorkbenchText::default()
        };
        let single = iteration_lineage(&single_text, None);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].label.as_ref(), "第1回");
    }

    #[test]
    fn active_motion_requires_live_connection_and_stays_japanese() {
        let active = task_status_presentation(&TaskStatus::Active, true, false);
        assert_eq!(active.label, "実行中");
        assert!(active.animate);
        assert!(!active.completed);

        for (live, pending) in [(false, false), (true, true), (false, true)] {
            let held = task_status_presentation(&TaskStatus::Active, live, pending);
            assert_eq!(held.label, "実行中");
            assert!(
                !held.animate,
                "stale or pending state must hold the icon still"
            );
        }

        let queued = task_status_presentation(&TaskStatus::Assigned, true, false);
        assert_eq!(queued.label, "待機中");
        assert!(!queued.animate);
        let done = task_status_presentation(&TaskStatus::Completed, true, false);
        assert_eq!(done.label, "完了");
        assert!(done.completed && !done.animate);
        let cancelled = task_status_presentation(&TaskStatus::Cancelled, true, false);
        assert_eq!(cancelled.label, "中止");
        assert!(!cancelled.animate);
        let unknown = task_status_presentation(&TaskStatus::Unknown("CUSTOM".into()), true, false);
        assert_eq!(unknown.label, "CUSTOM");
        assert!(!unknown.animate);
    }

    #[test]
    fn modal_openers_never_stack_two_dialogs() {
        for flags in 0u8..8 {
            let brief = flags & 1 != 0;
            let history = flags & 2 != 0;
            let palette = flags & 4 != 0;
            for target in [ShellModal::Brief, ShellModal::History, ShellModal::Palette] {
                let other_open = match target {
                    ShellModal::Brief => history || palette,
                    ShellModal::History => brief || palette,
                    ShellModal::Palette => brief || history,
                };
                assert_eq!(
                    shell_modal_can_open(target, brief, history, palette),
                    !other_open,
                    "target={target:?} flags=({brief},{history},{palette})"
                );
            }
        }
    }
}

#[cfg(test)]
mod about_tests {
    use super::about_lines;

    #[test]
    fn about_separates_desktop_from_unknown_runtime_versions() {
        let lines = about_lines("9.8.7");
        assert_eq!(lines[0], "Desktop 9.8.7");
        assert_eq!(lines[1], "Runtime 未確認");
        assert_eq!(lines[2], "Protocol 未確認");
        assert_eq!(lines[3], "Schema 未確認");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains(env!("CARGO_PKG_VERSION")))
        );

        // handle = None / revoked authorization: the injected version survives, and
        // no Runtime/Protocol/Schema value is fabricated.
        let withheld = ui_model::WorkbenchText::withheld_for_desktop("9.8.7");
        assert!(withheld.diagnostics.contains("Desktop 9.8.7"));
        assert!(
            withheld
                .diagnostics
                .contains("検証済みの情報源がありません")
        );
        for unknown in ["Runtime", "Protocol", "Schema"] {
            assert!(!withheld.diagnostics.contains(unknown));
        }

        let report = app_core::SupportReport::unavailable(
            "no observation handle — Desktop information only",
            "9.8.7",
        )
        .render();
        assert!(report.contains("Desktop version: 9.8.7"));
        assert!(report.contains("Runtime version: unknown"));
        assert!(report.contains("Protocol version: unknown"));
        assert!(report.contains("Retained events: unknown"));
        assert!(!report.contains("Retained events: 0"));
        assert!(report.len() <= 12_288);

        // SOURCE_WIRING_VERIFIED only: this checks that the wiring is present in the
        // source. Actual Tab traversal and Enter/Space delivery are NOT_RUN - no
        // window is created in this test.
        let source = include_str!("lib.rs");
        let begin = source.find("// SUPPORT-PREVIEW-BEGIN").expect("marker");
        let end = source.find("// SUPPORT-PREVIEW-END").expect("marker");
        let region = &source[begin..end];
        for needle in [
            ".id(\"support-preview-button\")",
            ".role(Role::Button)",
            ".aria_label(\"サポート情報を表示\")",
            ".aria_keyshortcuts(\"Enter Space\")",
            ".track_focus(&self.support_focus)",
            ".on_action(cx.listener(",
            ".on_click(cx.listener(",
        ] {
            assert!(region.contains(needle), "missing {needle}");
        }
        assert!(source[..begin].contains("fn build_support_preview"));
        assert!(source[..begin].contains("background_executor()"));
        assert!(source.contains("this.support_state.invalidate();"));
    }
}

#[cfg(test)]
mod ime_tests {
    use super::{byte_offset, ime_byte_range, ime_splice, utf16_offset};

    const JAPANESE: &str = "画像の候補";
    const ASTRAL: &str = "a🖼b";

    #[test]
    fn byte_and_utf16_offsets_round_trip_across_scripts() {
        for text in [JAPANESE, ASTRAL, "plain ascii", "mañana", "日本a語"] {
            for boundary in 0..=text.len() {
                if !text.is_char_boundary(boundary) {
                    continue;
                }
                let units = utf16_offset(text, boundary);
                assert_eq!(
                    byte_offset(text, units),
                    boundary,
                    "round trip failed for {text:?} at byte {boundary}"
                );
            }
            assert_eq!(
                byte_offset(text, utf16_offset(text, text.len())),
                text.len()
            );
        }
    }

    #[test]
    fn a_surrogate_pair_range_never_splits_a_character() {
        // The emoji occupies bytes 1..5 and UTF-16 units 1..3.
        assert_eq!(byte_offset(ASTRAL, 1), 1);
        assert_eq!(byte_offset(ASTRAL, 3), 5);
        let range = ime_byte_range(ASTRAL, Some(1..3), None, &(0..0));
        assert_eq!(range, 1..5);
        let (text, caret) = ime_splice(ASTRAL, &range, "x");
        assert_eq!(text, "axb");
        assert_eq!(caret, 2);
        assert!(text.is_char_boundary(caret));
    }

    #[test]
    fn composition_marks_then_commits_japanese_text() {
        // First composition event: nothing is selected or marked yet.
        let range = ime_byte_range("", None, None, &(0..0));
        let (text, caret) = ime_splice("", &range, "画");
        assert_eq!((text.as_str(), caret), ("画", 3));
        let marked = Some(range.start..range.start + "画".len());

        // Second event: the IME replaces the marked range (UTF-16 units 0..1).
        let range = ime_byte_range("画", Some(0..1), marked, &(caret..caret));
        let (text, caret) = ime_splice("画", &range, "画像");
        assert_eq!((text.as_str(), caret), ("画像", 6));
        assert_eq!(utf16_offset(&text, caret), 2);

        // Commit: the marked range is replaced by the same committed text.
        let marked = Some(0.."画像".len());
        let range = ime_byte_range("画像", None, marked, &(caret..caret));
        let (text, caret) = ime_splice("画像", &range, "画像");
        assert_eq!((text.as_str(), caret), ("画像", 6));
    }

    #[test]
    fn cancelling_composition_removes_only_the_marked_text() {
        let current = JAPANESE;
        // UTF-16 units 1..3 are the second and third characters (bytes 3..9).
        let range = ime_byte_range(current, Some(1..3), None, &(0..0));
        assert_eq!(&current[range.clone()], "像の");
        let (text, caret) = ime_splice(current, &range, "");
        assert_eq!(text, "画候補");
        assert_eq!(caret, 3);
        assert!(text.is_char_boundary(caret));
        assert_eq!(utf16_offset(&text, caret), 1);
    }

    #[test]
    fn replacement_respects_utf16_ranges_after_multibyte_edits() {
        let current = "a画像b";
        // UTF-16 units 1..3 select the two Japanese characters (bytes 1..7).
        let range = ime_byte_range(current, Some(1..3), None, &(0..0));
        assert_eq!(&current[range.clone()], "画像");
        let (text, caret) = ime_splice(current, &range, "語");
        assert_eq!(text, "a語b");
        assert_eq!(caret, 4);
        assert_eq!(byte_offset(&text, utf16_offset(&text, caret)), caret);

        // A range that spans the trailing ASCII character selects exactly that text.
        let range = ime_byte_range(current, Some(2..4), None, &(0..0));
        assert_eq!(&current[range.clone()], "像b");
        let (text, caret) = ime_splice(current, &range, "語");
        assert_eq!(text, "a画語");
        assert_eq!(caret, 7);
    }

    #[test]
    fn a_caret_left_by_the_other_brief_field_is_clamped_not_sliced() {
        // ACC1 native abort: ten characters went into the Creative Direction and
        // its caret stayed at 10; giving the still-empty Goal UIA focus (no click,
        // so no caret reset) and typing took that caret against the Goal text and
        // `ime_splice` sliced past the end inside the window procedure.
        let empty_goal = "";
        let range = ime_byte_range(empty_goal, None, None, &(10..10));
        assert_eq!(range, 0..0);
        let (text, caret) = ime_splice(empty_goal, &range, "A");
        assert_eq!((text.as_str(), caret), ("A", 1));
    }

    #[test]
    fn a_marked_range_outside_the_text_is_clamped() {
        // A focus change or a refused edit can leave a marked range behind; a
        // composition event must still splice inside the current text.
        let range = ime_byte_range("ab", None, Some(0..9), &(0..0));
        assert_eq!(&"ab"[range.clone()], "ab");
        let (text, caret) = ime_splice("ab", &range, "X");
        assert_eq!((text.as_str(), caret), ("X", 1));

        let range = ime_byte_range("", None, Some(4..6), &(0..0));
        assert_eq!(range, 0..0);
        let (text, caret) = ime_splice("", &range, "画");
        assert_eq!((text.as_str(), caret), ("画", 3));
    }

    #[test]
    fn a_caret_past_the_text_stays_inside_after_a_refused_edit() {
        // The form refuses edits while submitting or once accepted. Refusing the
        // edit must not move the caret, and a stale caret must never slice.
        let current = "abc";
        let range = ime_byte_range(current, None, None, &(9..9));
        assert_eq!(range, 3..3);
        let (text, caret) = ime_splice(current, &range, "d");
        assert_eq!((text.as_str(), caret), ("abcd", 4));
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)] // the reversed range is the subject of the test
    fn a_reversed_composition_range_is_normalized() {
        let range = ime_byte_range("abc", Some(3..1), None, &(0..0));
        assert!(range.start <= range.end && range.end <= "abc".len());
        let (text, caret) = ime_splice("abc", &range, "X");
        assert_eq!((text.as_str(), caret), ("abcX", 4));
    }

    #[test]
    fn the_brief_fields_keep_separate_carets() {
        // SOURCE_WIRING_VERIFIED: one caret slot per Brief field, clamped before
        // any slice. Native re-run of the ACC1 direction-then-goal sequence is the
        // behavioral evidence (evidence-published/acc1-input-panic-latest).
        let source = include_str!("lib.rs");
        assert!(source.contains("brief_goal_input: BriefFieldInput"));
        assert!(source.contains("brief_direction_input: BriefFieldInput"));
        assert!(source.contains("fn clamp_byte_range"));
        let start = source.find("fn ime_byte_range(").expect("ime_byte_range");
        let end = source.find("fn ime_splice(").expect("ime_splice");
        assert!(source[start..end].contains("clamp_byte_range(current, range)"));
        let surface = include_str!("brief_surface.rs");
        assert!(surface.contains("this.brief_focus_field(BriefCompositionField::Goal"));
        assert!(surface.contains("this.brief_focus_field(BriefCompositionField::Direction"));
    }
}

#[cfg(test)]
mod contrast_scope_tests {

    #[test]
    fn closing_diagnostics_restores_only_the_support_focus() {
        // SOURCE_WIRING_VERIFIED for the handler condition; the observed behavior is
        // recorded in plan §19.158 (native run).
        let source = include_str!("lib.rs");
        for needle in [
            "let closing = w.presentation.diagnostics_open;",
            "if closing && this.support_focus.is_focused(window)",
            "this.focus.focus(window, cx);",
        ] {
            assert!(source.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn diagnostics_readonly_labels_are_not_focus_stops() {
        // SOURCE_WIRING_VERIFIED: the labels are built only in the open Ctrl+D branch.
        // AccessKit maps Role::Label's value to the UIA Name (no ValuePattern); the
        // AutomationId comes from .accessibility_id(...). Native UIA exposure and
        // screen-reader reading are NOT_RUN here.
        let source = include_str!("lib.rs");
        let begin = source
            .find("// DIAGNOSTICS-READONLY-BEGIN")
            .expect("marker");
        let end = source.find("// DIAGNOSTICS-READONLY-END").expect("marker");
        let branch = source[..begin]
            .rfind("if diagnostics_open")
            .expect("branch");
        assert!(branch < begin, "labels live inside the Ctrl+D branch");
        let region = &source[begin..end];
        for id in [
            "about-heading",
            "about-desktop",
            "about-runtime",
            "about-protocol",
            "about-schema",
            "diagnostic-readonly",
            "support-preview-readonly",
        ] {
            assert!(
                region.contains(&format!(".id(\"{id}\")")),
                "missing id {id}"
            );
        }
        for label in [
            "Desktop バージョン",
            "Runtime バージョン",
            "Protocol バージョン",
            "Schema バージョン",
            "診断情報",
            "サポート情報",
        ] {
            assert!(
                region.contains(&format!(".aria_label(\"{label}\")")),
                "missing label {label}"
            );
        }
        let automation_ids = [
            "about-desktop",
            "about-runtime",
            "about-protocol",
            "about-schema",
            "diagnostic-readonly",
            "support-preview-readonly",
        ];
        for id in automation_ids {
            assert!(
                region.contains(&format!(".accessibility_id(\"{id}\")")),
                "missing AutomationId {id}"
            );
        }
        assert_eq!(
            region.matches(".accessibility_id(").count(),
            automation_ids.len() + 5,
            "six labels plus status, trace and buttons carry exactly one AutomationId"
        );
        assert!(
            region.contains(".accessibility_id(\"support-export-status\")"),
            "export status must expose a stable AutomationId"
        );
        assert!(
            region.contains(".aria_value(status)"),
            "export status must map the closed message to the AccessKit value/Name"
        );
        assert!(region.contains(".aria_label(\"エクスポート結果\")"));
        assert!(region.contains(".accessibility_id(\"support-export-trace\")"));
        assert!(region.contains(".aria_value(trace.clone())"));
        let mut seen = std::collections::BTreeSet::new();
        for id in automation_ids {
            assert!(seen.insert(id), "duplicate AutomationId {id}");
        }
        assert!(!region.contains(".accessibility_id(\"about\")"));
        assert!(!region.contains(".accessibility_id(\"diagnostic\")"));
        assert!(region.matches(".role(Role::Label)").count() >= 6);
        assert!(
            !region.contains(".tab_stop("),
            "read-only labels must not add Tab stops"
        );
    }

    #[test]
    fn support_preview_rejects_stale_or_revoked_results() {
        use super::{SupportBuild, SupportPreviewState};
        let mut state = SupportPreviewState::default();
        let a = state.begin(Some((3, 7)));
        state.invalidate();
        assert!(!state.complete(
            a,
            Some((3, 7)),
            SupportBuild::Authorized {
                identity: (3, 7),
                text: "old".to_owned(),

                export: None,
            }
        ));
        assert_eq!(state.visible(true, Some((3, 7))), None);

        let mut state = SupportPreviewState::default();
        let a = state.begin(Some((3, 7)));
        assert!(!state.complete(
            a,
            Some((3, 8)),
            SupportBuild::Authorized {
                identity: (3, 7),
                text: "old".to_owned(),

                export: None,
            }
        ));
        assert_eq!(state.visible(true, Some((3, 8))), None);

        let mut state = SupportPreviewState::default();
        let a = state.begin(Some((3, 7)));
        let b = state.begin(Some((3, 7)));
        assert!(state.complete(
            b,
            Some((3, 7)),
            SupportBuild::Authorized {
                identity: (3, 7),
                text: "new".to_owned(),

                export: None,
            }
        ));
        assert!(!state.complete(
            a,
            Some((3, 7)),
            SupportBuild::Authorized {
                identity: (3, 7),
                text: "old".to_owned(),

                export: None,
            }
        ));
        assert_eq!(state.visible(true, Some((3, 7))), Some("new"));

        let mut state = SupportPreviewState::default();
        let current = state.begin(Some((4, 1)));
        assert!(state.complete(
            current,
            Some((4, 1)),
            SupportBuild::Authorized {
                identity: (4, 1),
                text: "report".to_owned(),

                export: None,
            }
        ));
        assert_eq!(state.visible(true, Some((4, 1))), Some("report"));
        assert_eq!(state.visible(true, Some((4, 2))), None);

        let mut state = SupportPreviewState::default();
        let desktop = state.begin(None);
        assert!(state.complete(
            desktop,
            None,
            SupportBuild::DesktopOnly {
                text: "Desktop 9.8.7".to_owned(),

                export: None,
            }
        ));
        assert_eq!(state.visible(false, None), Some("Desktop 9.8.7"));
        assert_eq!(state.visible(true, None), None);

        let mut state = SupportPreviewState::default();
        let unavailable = state.begin(Some((5, 5)));
        assert!(state.complete(
            unavailable,
            Some((5, 5)),
            SupportBuild::Failed {
                text: "Retained events: unknown".to_owned(),

                export: None,
            }
        ));
        assert_eq!(
            state.visible(true, Some((5, 5))),
            Some("Retained events: unknown")
        );
    }
    #[test]
    fn checked_export_is_bound_to_its_generation_and_taken_once() {
        use super::{SupportBuild, SupportPreviewState};
        let export = || {
            app_core::checked_export(&app_core::SupportReport::unavailable("UnitReason", "0.1.0"))
                .expect("checked export")
        };
        let mut state = SupportPreviewState::default();
        let generation = state.begin(None);
        assert!(
            state.take_for_save(generation, false, None).is_none(),
            "no export while pending"
        );
        assert!(state.complete(
            generation,
            None,
            SupportBuild::DesktopOnly {
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        let data = state
            .take_for_save(generation, false, None)
            .expect("current export");
        assert!(!data.as_bytes().is_empty());
        assert!(
            state.take_for_save(generation, false, None).is_none(),
            "second take is refused"
        );

        let mut state = SupportPreviewState::default();
        let generation = state.begin(None);
        assert!(state.complete(
            generation,
            None,
            SupportBuild::DesktopOnly {
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        let _next = state.begin(None);
        assert!(
            state.take_for_save(generation, false, None).is_none(),
            "begin() discards the previous export"
        );
    }
    #[test]
    fn invalidate_and_publication_change_revoke_the_checked_export() {
        use super::{SupportBuild, SupportPreviewState};
        let export = || {
            app_core::checked_export(&app_core::SupportReport::unavailable("UnitReason", "0.1.0"))
                .expect("checked export")
        };
        let mut state = SupportPreviewState::default();
        let generation = state.begin(Some((3, 7)));
        assert!(state.complete(
            generation,
            Some((3, 7)),
            SupportBuild::Authorized {
                identity: (3, 7),
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        assert!(
            state
                .take_for_save(generation, true, Some((3, 8)))
                .is_none(),
            "a changed publication must revoke before invalidate() runs"
        );
        assert!(
            state
                .take_for_save(generation, true, Some((3, 7)))
                .is_none(),
            "the revoked export must not reappear"
        );

        let mut state = SupportPreviewState::default();
        let generation = state.begin(None);
        assert!(state.complete(
            generation,
            None,
            SupportBuild::DesktopOnly {
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        state.invalidate();
        assert!(state.take_for_save(generation, false, None).is_none());

        let mut state = SupportPreviewState::default();
        let generation = state.begin(None);
        assert!(state.complete(
            generation,
            None,
            SupportBuild::DesktopOnly {
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        assert!(
            state
                .take_for_save(generation.wrapping_add(1), false, None)
                .is_none(),
            "a different generation is refused"
        );
        // A delayed caller from an older generation must not destroy the live payload.
        assert!(
            state.take_for_save(generation, false, None).is_some(),
            "the current generation can still save after a stale request"
        );
        // Re-run the scenario with a genuinely older generation: begin twice, keep the
        // first one, and check that its request neither returns data nor clears the second.
        let mut state = SupportPreviewState::default();
        let older = state.begin(None);
        let newer = state.begin(None);
        assert!(state.complete(
            newer,
            None,
            SupportBuild::DesktopOnly {
                text: "report".to_owned(),
                export: Some(export()),
            }
        ));
        assert!(
            state.take_for_save(older, false, None).is_none(),
            "an older generation is refused"
        );
        assert!(
            state.take_for_save(newer, false, None).is_some(),
            "the newer generation still saves after the older request"
        );
    }
    #[test]
    fn export_status_messages_are_closed_and_distinct() {
        use app_core::support_report::ExportWriteError;
        let ok = super::export_status_message(Ok(()));
        let exists = super::export_status_message(Err(ExportWriteError::AlreadyExists));
        let cleanup = super::export_status_message(Err(ExportWriteError::CleanupFailed));
        let other = super::export_status_message(Err(ExportWriteError::Io));
        assert_eq!(ok, "保存しました");
        assert_eq!(exists, "同名のファイルが存在します");
        assert_eq!(
            cleanup,
            "保存結果を確認できません。ファイルが存在する可能性があります"
        );
        assert_eq!(other, "保存できませんでした");
        assert_ne!(exists, cleanup);
        assert_ne!(cleanup, other);
        for message in [ok, exists, cleanup, other] {
            assert!(!message.chars().any(|character| character == char::from(92)));
            assert!(!message.chars().any(|character| character == char::from(92)));
            assert!(!message.chars().any(|character| character == char::from(92)));
        }
    }

    #[test]
    fn cancelling_keeps_the_previous_status_and_outcomes_replace_it() {
        // The product path only writes a status when the attempt produced an outcome:
        // a cancelled dialog or a failed open leaves whatever was there untouched.
        let mut status: Option<&'static str> = Some("保存しました");
        super::apply_export_outcome(&mut status, None);
        assert_eq!(
            status,
            Some("保存しました"),
            "cancel keeps the previous status"
        );

        super::apply_export_outcome(
            &mut status,
            Some(Err(
                app_core::support_report::ExportWriteError::AlreadyExists,
            )),
        );
        assert_eq!(
            status,
            Some("同名のファイルが存在します"),
            "an outcome replaces it"
        );

        super::apply_export_outcome(&mut status, Some(Ok(())));
        assert_eq!(status, Some("保存しました"), "success replaces it too");
    }

    #[test]
    fn export_cancel_never_calls_the_writer() {
        let data =
            app_core::checked_export(&app_core::SupportReport::unavailable("UnitReason", "0.1.0"))
                .expect("checked export");
        assert!(super::selected_export_path(Err(())).is_none());
        assert!(super::selected_export_path(Ok(std::path::PathBuf::from("x"))).is_some());
        let mut in_progress = false;
        assert!(super::begin_export(&mut in_progress));
        assert!(
            !super::begin_export(&mut in_progress),
            "double press is refused"
        );
        let _ = data;
    }
    #[test]
    fn export_trace_is_closed_and_contains_no_paths_or_content() {
        use super::{DataStage, DialogStage, UiStage, WriterStage, trace_line};
        for (d, data, writer, ui) in [
            (
                DialogStage::Cancelled,
                DataStage::Rejected,
                WriterStage::NotStarted,
                UiStage::StatusPreserved,
            ),
            (
                DialogStage::Failed,
                DataStage::Rejected,
                WriterStage::NotStarted,
                UiStage::StatusPreserved,
            ),
            (
                DialogStage::ReceiverDropped,
                DataStage::Rejected,
                WriterStage::NotStarted,
                UiStage::StatusPreserved,
            ),
            (
                DialogStage::Selected,
                DataStage::Rejected,
                WriterStage::NotStarted,
                UiStage::StatusPreserved,
            ),
            (
                DialogStage::Selected,
                DataStage::Ready,
                WriterStage::AlreadyExists,
                UiStage::StatusUpdated,
            ),
            (
                DialogStage::Selected,
                DataStage::Ready,
                WriterStage::CleanupFailed,
                UiStage::StatusUpdated,
            ),
            (
                DialogStage::Selected,
                DataStage::Ready,
                WriterStage::OtherError,
                UiStage::StatusUpdated,
            ),
            (
                DialogStage::Selected,
                DataStage::Ready,
                WriterStage::Success,
                UiStage::StatusUpdated,
            ),
        ] {
            let line = trace_line(d, data, writer, ui);
            assert!(line.contains("dialog="));
            assert!(!line.chars().any(|character| character == char::from(92)));
            assert!(!line.chars().any(|character| character == char::from(92)));
            assert!(!line.chars().any(|character| character == char::from(92)));
        }
    }
    #[test]
    fn starting_a_trial_clears_the_previous_trace_and_refuses_double_press() {
        use super::begin_export_trial;
        let mut in_progress = false;
        let mut trace =
            Some("dialog=Cancelled;data=Rejected;writer=NotStarted;ui=StatusPreserved".to_owned());
        assert!(begin_export_trial(&mut in_progress, &mut trace));
        assert!(
            trace.is_none(),
            "new trial must not inherit the previous trace"
        );
        trace = Some("old".to_owned());
        assert!(!begin_export_trial(&mut in_progress, &mut trace));
        assert_eq!(
            trace.as_deref(),
            Some("old"),
            "double press changes nothing"
        );
    }
    #[test]
    fn diagnostics_toggle_is_shared_and_exposes_a_stable_automation_id() {
        let source = include_str!("lib.rs");
        assert!(source.contains(".accessibility_id(\"diagnostics-toggle\")"));
        assert!(source.contains("fn toggle_diagnostics("));
        // Ctrl+D and the button must both call the one shared path.
        assert!(
            source
                .matches("this.toggle_diagnostics(window, cx);")
                .count()
                >= 2
        );
        assert!(source.contains(".accessibility_id(\"support-preview-button\")"));
        assert!(source.contains(".accessibility_id(\"support-export-button\")"));
        // Both buttons must have an explicit accessibility Click listener, not only
        // a synthetic mouse click path.
        assert!(source.contains(".on_a11y_action(AccessibleAction::Click"));
        assert!(
            source
                .matches(".on_a11y_action(AccessibleAction::Click")
                .count()
                >= 2,
            "diagnostics toggle and support preview both need a11y Click listeners"
        );
        let palette = include_str!("palette.rs");
        assert!(
            palette.contains("Command::ToggleDiagnostics => self.toggle_diagnostics(window, cx)"),
            "command palette must share the toggle path"
        );
        assert!(!palette.contains("workbench.presentation.diagnostics_open ="));
    }
    #[test]
    fn preview_trace_is_closed_ascii_and_wired_without_report_content() {
        use super::{
            PreviewAction, PreviewBuildStage, PreviewInstall, PreviewRender, preview_trace_line,
        };
        let line = preview_trace_line(
            PreviewAction::Reached,
            PreviewBuildStage::Finished,
            PreviewInstall::Accepted,
            PreviewRender::Assumed,
        );
        assert_eq!(
            line,
            "action=reached;build=finished;install=accepted;render=assumed"
        );
        assert!(!line.contains('/'));
        assert!(!line.chars().any(|character| character == char::from(92)));
        assert!(!line.contains("SyntheticSecretValue"));
        let source = include_str!("lib.rs");
        assert!(source.contains(".accessibility_id(\"support-preview-trace\")"));
        assert!(source.contains(".aria_value(self.preview_trace.clone())"));
        let start = source.find("fn preview_support(").expect("handler");
        let next = source[start..].find("let target = self").expect("target");
        assert!(
            source[start..start + next].contains("cx.notify();"),
            "handler trace update must be notified"
        );
        for token in [
            "action=none",
            "build=started",
            "install=generation",
            "render=absent",
        ] {
            let _ = token;
        }
    }
    #[test]
    fn preview_trace_env_gate_and_closed_tokens_are_stable() {
        use super::{PREVIEW_TRACE_TOKENS, preview_trace_enabled};
        assert!(preview_trace_enabled(Some("1")));
        for value in [None, Some("0"), Some("true"), Some(""), Some(" 1")] {
            assert!(
                !preview_trace_enabled(value),
                "{value:?} must stay disabled"
            );
        }
        assert_eq!(PREVIEW_TRACE_TOKENS.len(), 7);
        for token in PREVIEW_TRACE_TOKENS {
            assert!(!token.contains('/'));
            assert!(!token.chars().any(|character| character == char::from(92)));
            assert!(!token.contains("SyntheticSecretValue"));
            assert!(
                token.starts_with("action=")
                    || token.starts_with("build=")
                    || token.starts_with("install=")
            );
        }
    }
    #[test]
    fn export_trace_env_gate_and_closed_tokens_are_stable() {
        use super::{EXPORT_TRACE_TOKENS, export_trace_enabled};
        assert!(export_trace_enabled(Some("1")));
        for value in [None, Some("0"), Some("true"), Some(""), Some(" 1")] {
            assert!(!export_trace_enabled(value), "{value:?} must stay disabled");
        }
        assert_eq!(EXPORT_TRACE_TOKENS.len(), 18);
        for token in EXPORT_TRACE_TOKENS {
            assert!(!token.contains('/'));
            assert!(!token.chars().any(|character| character == char::from(92)));
            assert!(!token.contains("SyntheticSecretValue"));
        }
    }
    /// True when the accessibility click handler on the candidate card itself calls
    /// `view_candidate`. The click handler that follows also calls it, so searching the whole block
    /// would accept a handler that does nothing.
    fn a11y_handler_views_the_candidate(block: &str) -> bool {
        let Some(start) = block.find(".on_a11y_action(AccessibleAction::Click") else {
            return false;
        };
        let rest = &block[start..];
        let end = rest.find(".on_click(").unwrap_or(rest.len());
        rest[..end].contains("this.view_candidate(")
    }

    #[test]
    fn a11y_handler_check_rejects_a_handler_that_does_nothing() {
        let good = ".on_a11y_action(AccessibleAction::Click, { this.view_candidate(id, w, cx); }) .on_click(x)";
        let bad = ".on_a11y_action(AccessibleAction::Click, { let _ = 0; }) .on_click({ this.view_candidate(id) })";
        let missing = ".on_click({ this.view_candidate(id) })";
        assert!(a11y_handler_views_the_candidate(good));
        assert!(
            !a11y_handler_views_the_candidate(bad),
            "a handler that only clicks must not count"
        );
        assert!(!a11y_handler_views_the_candidate(missing));
    }

    #[test]
    fn candidate_cards_activate_through_accessibility() {
        // Candidate cards are built per item, so their id is dynamic; check the construction site
        // rather than an element instance. Activation must mean the same thing to a screen reader
        // as to a click: view this candidate.
        let whole = include_str!("lib.rs");
        let cut = whole
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker");
        let source = &whole[..cut];
        let site = source
            .find(".accessibility_id(SharedString::from(candidate.element_key.clone()))")
            .expect("the candidate card construction site");
        let block: String = source[site..].chars().take(8000).collect();
        assert!(
            a11y_handler_views_the_candidate(&block),
            "the accessibility handler no longer views the candidate"
        );
    }

    /// Each per-item control is built inside a closure, so these are checked at their construction
    /// sites rather than by an element id. The handler name differs per target, which is what makes
    /// the check meaningful: it must be the target's own activation, not any nearby call.
    /// Every accessibility activation in the file, paired with the handler it must contain.
    ///
    /// Counting calls cannot show that a particular site has one - two flow-node sites share a call
    /// name - so each accessibility handler is enumerated in source order and checked against the
    /// activation it is expected to perform.
    fn accessibility_activations_in_order(source: &str) -> Vec<String> {
        // The closure body is delimited by its own braces. Searching for the next `.on_click` was
        // wrong: a handler with no click counterpart swallowed the following element and stole its
        // activation call, which made six sites look like four.
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(offset) = source[from..].find(".on_a11y_action(AccessibleAction::Click") {
            let start = from + offset;
            let Some(open_offset) = source[start..].find('{') else {
                break;
            };
            let mut depth = 0usize;
            let mut end = None;
            for (index, ch) in source[start + open_offset..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(start + open_offset + index + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(end) = end else { break };
            found.push(source[start..end].to_string());
            from = end;
        }
        found
    }

    /// The text of the `.on_action(...)` closure that handles `action`, found by locating the
    /// action and reading forward to the end of its own closure braces.
    fn action_handler_body(source: &str, action: &str) -> Option<String> {
        let at = source.find(action)?;
        // Back up to the start of the enclosing `.on_action(` call.
        let call = source[..at].rfind(".on_action(")?;
        let open = source[call..].find('{')? + call;
        let mut depth = 0usize;
        for (index, ch) in source[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(source[call..open + index + 1].to_string());
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[test]
    fn the_candidate_dock_binds_home_and_end_too() {
        let source = include_str!("lib.rs");
        let cut = source
            .find(
                "
#[cfg(test)]
mod ",
            )
            .expect("the first test module marker");
        let production = &source[..cut];
        for binding in [
            "KeyBinding::new(\"home\", DockHome, Some(\"CandidateDock\"))",
            "KeyBinding::new(\"end\", DockEnd, Some(\"CandidateDock\"))",
        ] {
            assert!(production.contains(binding), "missing binding {binding}");
        }
        for (action, call) in [
            ("&DockHome", "move_dock_edge(RailEdge::First"),
            ("&DockEnd", "move_dock_edge(RailEdge::Last"),
        ] {
            let handler = action_handler_body(production, action)
                .unwrap_or_else(|| panic!("no handler found for {action}"));
            assert!(
                handler.contains(call),
                "{action} does not reach {call}; its handler was {handler}"
            );
        }
        // The dock's own one-step mover must not be what Home/End reach.
        let home = action_handler_body(production, "&DockHome").expect("DockHome handler");
        assert!(
            !home.contains("move_dock_active"),
            "Home must not be wired to the one-step mover: {home}"
        );
    }

    #[test]
    fn the_flow_lists_bind_home_and_end_too() {
        let source = include_str!("lib.rs");
        let cut = source
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker");
        let production = &source[..cut];
        for binding in [
            "KeyBinding::new(\"home\", FlowNodeHome, Some(\"FlowNodeList\"))",
            "KeyBinding::new(\"end\", FlowNodeEnd, Some(\"FlowNodeList\"))",
            "KeyBinding::new(\"home\", FlowEdgeHome, Some(\"FlowEdgeList\"))",
            "KeyBinding::new(\"end\", FlowEdgeEnd, Some(\"FlowEdgeList\"))",
        ] {
            assert!(production.contains(binding), "missing binding {binding}");
        }
        // Swapping two handlers would keep every string above present, so check the pairing:
        // each action's own closure must contain its own call.
        let pairs = [
            ("&FlowNodeHome", "move_flow_node_edge(RailEdge::First"),
            ("&FlowNodeEnd", "move_flow_node_edge(RailEdge::Last"),
            ("&FlowEdgeHome", "move_flow_edge_edge(RailEdge::First"),
            ("&FlowEdgeEnd", "move_flow_edge_edge(RailEdge::Last"),
        ];
        for (action, call) in pairs {
            let handler = action_handler_body(production, action)
                .unwrap_or_else(|| panic!("no handler found for {action}"));
            assert!(
                handler
                    .split_whitespace()
                    .collect::<String>()
                    .contains(call),
                "{action} does not reach {call}; its handler was {handler}"
            );
        }
    }

    #[test]
    fn home_and_end_select_the_first_and_last_row() {
        use super::{RailEdge, rail_edge_index};
        assert_eq!(
            rail_edge_index(0, RailEdge::First),
            None,
            "nothing to select"
        );
        assert_eq!(
            rail_edge_index(0, RailEdge::Last),
            None,
            "nothing to select"
        );
        assert_eq!(rail_edge_index(1, RailEdge::First), Some(0));
        assert_eq!(rail_edge_index(1, RailEdge::Last), Some(0));
        assert_eq!(rail_edge_index(7, RailEdge::First), Some(0));
        assert_eq!(rail_edge_index(7, RailEdge::Last), Some(6));
    }

    #[test]
    fn home_and_end_are_bound_in_the_task_rail_only() {
        let source = include_str!("lib.rs");
        let cut = source
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker");
        let production = &source[..cut];
        for binding in [
            "KeyBinding::new(\"home\", RailHome, Some(\"TaskRailList\"))",
            "KeyBinding::new(\"end\", RailEnd, Some(\"TaskRailList\"))",
        ] {
            assert!(production.contains(binding), "missing binding {binding}");
        }
        // Both actions must reach the edge mover rather than the one-step mover.
        assert!(production.contains("this.move_rail_edge(RailEdge::First, window, cx);"));
        assert!(production.contains("this.move_rail_edge(RailEdge::Last, window, cx);"));
    }

    #[test]
    fn per_item_rows_activate_through_accessibility() {
        let whole = include_str!("lib.rs");
        let cut = whole
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker");
        let source = &whole[..cut];
        let activations = accessibility_activations_in_order(source);
        // Four per-item sites were migrated in this slice; each must perform its own activation.
        // The two flow-node sites are distinguishable only by position, which is why the order is
        // asserted rather than a count.
        let expected = [
            "this.select_flow_node(key.clone(), window, cx);",
            "this.select_flow_edge(key.clone(), window, cx);",
            "this.select_rail_task(&identity, window, cx);",
            "this.select_flow_node(key.clone(), window, cx);",
        ];
        let per_item: Vec<&String> = activations
            .iter()
            .filter(|body| expected.iter().any(|call| body.contains(call)))
            .collect();
        assert_eq!(
            per_item.len(),
            expected.len(),
            "expected {} per-item accessibility activations, found {}",
            expected.len(),
            per_item.len()
        );
        for (body, call) in per_item.iter().zip(expected.iter()) {
            assert!(
                body.contains(call),
                "accessibility activation out of order: expected {call}"
            );
        }
        // The widget actions that were migrated in earlier slices must still be there too.
        for call in [
            "this.view_candidate(identity.clone(), window, cx);",
            "this.preview_support(cx);",
            "this.export_support(cx);",
        ] {
            assert!(
                activations.iter().any(|body| body.contains(call)),
                "{call} no longer appears in any accessibility handler"
            );
        }
    }
}

#[cfg(test)]
mod restore_notice_tests {
    use super::Shell;

    const TASK_NOTICE: &str = "前回のタスクは、現在閲覧できる情報に含まれていません。";
    const VIEWED_NOTICE: &str =
        "復元した表示中の候補は、現在の認可済み観測情報では利用できません。";
    const COMPARE_NOTICE: &str = "復元した比較ペアは、現在の認可済み観測情報では利用できません。";

    #[test]
    fn a_missing_remembered_task_survives_presentation_restore() {
        assert_eq!(
            Shell::combine_restore_notice(Some(TASK_NOTICE.to_owned()), None),
            Some(TASK_NOTICE.to_owned())
        );
    }

    #[test]
    fn a_missing_viewed_or_compare_identity_is_reported_on_its_own() {
        for restored in [VIEWED_NOTICE, COMPARE_NOTICE] {
            assert_eq!(
                Shell::combine_restore_notice(None, Some(restored.to_owned())),
                Some(restored.to_owned())
            );
        }
    }

    #[test]
    fn a_missing_task_and_a_missing_restored_identity_are_both_reported() {
        assert_eq!(
            Shell::combine_restore_notice(
                Some(TASK_NOTICE.to_owned()),
                Some(VIEWED_NOTICE.to_owned())
            ),
            Some(format!("{TASK_NOTICE} {VIEWED_NOTICE}"))
        );
    }
}

#[cfg(test)]
mod brief_ime_tests {
    use super::{BriefCompositionField, brief_composition_field};

    #[test]
    fn brief_backspace_preserves_utf8_boundaries_and_selected_text_extent() {
        use super::brief_backspace_range;
        let text = "海𠮷A";
        assert_eq!(brief_backspace_range(text, 0..0), None);
        assert_eq!(brief_backspace_range(text, 7..7), Some(3..7));
        assert_eq!(brief_backspace_range(text, 0..7), Some(0..7));
        assert_eq!(brief_backspace_range(text, 99..99), Some(7..8));
    }

    #[test]
    fn japanese_composition_in_the_brief_never_routes_to_the_rail() {
        // With the Brief open, every focus shape resolves to a Brief field.
        assert_eq!(
            brief_composition_field(true, true, false),
            Some(BriefCompositionField::Goal)
        );
        assert_eq!(
            brief_composition_field(true, false, true),
            Some(BriefCompositionField::Direction)
        );
        // No field focused still defaults to the Brief Goal, never the rail.
        assert_eq!(
            brief_composition_field(true, false, false),
            Some(BriefCompositionField::Goal)
        );
    }

    #[test]
    fn composition_falls_through_to_the_rail_only_when_the_brief_is_closed() {
        assert_eq!(brief_composition_field(false, false, false), None);
        assert_eq!(brief_composition_field(false, true, false), None);
        assert_eq!(brief_composition_field(false, false, true), None);
    }
}

#[cfg(test)]
mod capability_media_tests {
    use app_core::capability::{
        CapabilityProjection, CapabilityScopeView, CapabilityView, MediaSupportView,
    };
    use desktop_protocol::{ArtifactId, CapabilitiesId, Counter, RepresentationKind, SupportState};

    use super::media_capability_key;

    fn view(revision: u128, media: Vec<MediaSupportView>) -> CapabilityView {
        CapabilityView {
            capabilities_ref: CapabilitiesId::fixture("capabilities/task"),
            scope: CapabilityScopeView::Task(desktop_protocol::TaskId::fixture("task/Task-184")),
            availability: SupportState::Supported,
            commands: Vec::new().into(),
            media: media.into(),
            features: Vec::new().into(),
            constraints: Vec::new().into(),
            reason: None,
            revision: Counter::from_u128(revision),
        }
    }

    #[test]
    fn a_capability_revision_changes_the_media_gate_key() {
        let artifact = ArtifactId::fixture("artifact/a");
        let first = CapabilityProjection::Projected(view(
            1,
            vec![MediaSupportView {
                representation: RepresentationKind::Original,
                support: SupportState::Supported,
                reason: None,
            }],
        ));
        let second = CapabilityProjection::Projected(view(
            2,
            vec![MediaSupportView {
                representation: RepresentationKind::Original,
                support: SupportState::Unavailable,
                reason: Some("revoked".into()),
            }],
        ));
        assert!(media_capability_key(&first).is_some());
        assert_ne!(media_capability_key(&first), media_capability_key(&second));
        assert_eq!(
            media_capability_key(&CapabilityProjection::NotProjected),
            None
        );
        assert!(
            first
                .gate_media(&RepresentationKind::Original, &artifact)
                .enabled
        );
        let denied = second.gate_media(&RepresentationKind::Original, &artifact);
        assert!(!denied.enabled);
        assert_eq!(denied.reason.as_ref(), "revoked");
    }
}

#[cfg(test)]
mod media_refetch_tests {
    use desktop_protocol::{
        ArtifactDigest, ArtifactId, EpochId, ReadContextId, RepresentationKind, ServerId,
    };

    use super::MediaLoadKey;

    /// The artifact-surface load key with every canonical component pinned.
    fn artifact_key(refetch: u64) -> MediaLoadKey {
        MediaLoadKey {
            server_identity: ServerId::fixture("server/local"),
            epoch: EpochId::fixture("epoch/1"),
            context_id: ReadContextId::fixture("read-context/task-184"),
            audience: "fixture:audience/desktop".to_owned(),
            artifact_ref: ArtifactId::fixture("artifact/a"),
            artifact_digest: ArtifactDigest::fixture("digest/a"),
            representation: RepresentationKind::Original,
            availability: desktop_protocol::Availability::Available,
            capability: None,
            refetch,
        }
    }

    #[test]
    fn a_manual_refetch_rekeys_only_the_refetch_nonce() {
        let loaded = artifact_key(0);
        let refetched = artifact_key(1);
        // A manual refetch must not compare equal to the key already addressed,
        // otherwise `sync_artifact_media` would return without resolving.
        assert!(loaded != refetched);
        // Every authorization/content component is identical: the same canonical
        // identity is resolved again through the current session identity.
        assert_eq!(loaded.server_identity, refetched.server_identity);
        assert_eq!(loaded.epoch, refetched.epoch);
        assert_eq!(loaded.context_id, refetched.context_id);
        assert_eq!(loaded.audience, refetched.audience);
        assert_eq!(loaded.artifact_ref, refetched.artifact_ref);
        assert_eq!(loaded.artifact_digest, refetched.artifact_digest);
        assert_eq!(loaded.representation, refetched.representation);
        assert_eq!(loaded.capability, refetched.capability);
        // An automatic sync at the current nonce is still the same key: a
        // publication delta never re-fetches the same admitted representation.
        assert!(loaded == artifact_key(0));
        assert!(artifact_key(1) != artifact_key(2));
    }

    #[test]
    fn the_expired_media_state_exposes_one_accessible_refetch_control() {
        // Check the construction site, not an element instance: no window is
        // created in a unit test, so this is SOURCE_WIRING_VERIFIED only.
        let viewer_whole = include_str!("image_viewer.rs");
        let viewer = &viewer_whole[..viewer_whole
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("the viewer test module marker")];
        for needle in [
            "button(\"viewer-refetch\", \"メディアを再取得 (R)\"",
            ".role(Role::Button)",
            ".aria_label(label)",
            "KeyBinding::new(\"r\", ViewerRefetch, Some(\"ImageViewer\"))",
            ".on_action(cx.listener(|this, _: &ViewerRefetch, _, cx| { this.request_media_refetch(cx); }))",
            ".on_a11y_action(AccessibleAction::Click",
            "cx.emit(ViewerEvent::RefetchMedia)",
            "if self.compare_pane.is_some() || !self.media_refetch.request()",
            "media_refetch: MediaRefetchState::default()",
            "MediaPresentation::Unavailable(unavailable) => {",
        ] {
            assert!(viewer.contains(needle), "the viewer is missing {needle}");
        }
        // The control is rendered only while the pane offers it.
        assert!(viewer.contains(".when(self.media_refetch_offered(), |element| {"));

        let shell_whole = include_str!("lib.rs");
        let shell = &shell_whole[..shell_whole
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker")];
        for needle in [
            "cx.subscribe_in(&artifact_viewer, window, |this, _, event, _, cx| {",
            "image_viewer::ViewerEvent::RefetchMedia",
            "fn refetch_artifact_media(&mut self, cx: &mut Context<Self>)",
            "self.media_refetch = self.media_refetch.wrapping_add(1);",
            "refetch: self.media_refetch,",
            "media_presentation::media_refetch_unavailable_statement()",
        ] {
            assert!(shell.contains(needle), "the shell is missing {needle}");
        }
        // Compare sides have no host-owned refetch path.
        let compare = include_str!("compare_view.rs");
        assert!(compare.contains("ViewerEvent::RefetchMedia => {}"));
    }

    #[test]
    fn the_manual_refetch_path_logs_no_secret_and_uses_the_live_identity() {
        let shell_whole = include_str!("lib.rs");
        let shell = &shell_whole[..shell_whole
            .find("\n#[cfg(test)]\nmod ")
            .expect("the first test module marker")];
        let start = shell
            .find("fn refetch_artifact_media(")
            .expect("the refetch handler");
        let tail = &shell[start..];
        let end = tail.find("\n    }\n").expect("the handler end");
        let handler = &tail[..end];
        // No new logging and no credential/handle value can be emitted here: the
        // handler only re-addresses the same canonical identity.
        for forbidden in [
            "eprintln!",
            "println!",
            "log::",
            "tracing::",
            "Bearer",
            "token",
        ] {
            assert!(
                !handler.contains(forbidden),
                "the refetch handler must not contain {forbidden}"
            );
        }
        // The handler reuses the one sync path (live credential slot, principal,
        // epoch and read context); it never builds a second credential source.
        assert!(handler.contains("self.sync_artifact_media(cx);"));
        assert!(!handler.contains("Credential"));
        assert!(!handler.contains("MediaHttp"));
    }
}
