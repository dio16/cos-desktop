//! NAV2 Creative Brief surface (S1): catalog load, frozen form, submit states.
//!
//! The surface is presentation only: the form model lives in
//! [`ui_model::brief`], the catalog and command route live in app-core, and no
//! task row is created locally. Acceptance is shown as a receipt state; the
//! task appears only when the observation projection delivers it.

use super::*;
use ui_model::brief::BriefState;

/// Catalog load state for the Brief surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BriefCatalogState {
    /// Not requested yet.
    Idle,
    /// Request in flight.
    Loading,
    /// Authenticated catalog installed.
    Loaded,
    /// Read failed; the fixed label is shown.
    Unavailable(&'static str),
}

/// One Brief text field bound to GPUI's input handler.
pub(super) struct BriefInputRegistration {
    pub(super) entity: Entity<Shell>,
    pub(super) focus: FocusHandle,
}

impl IntoElement for BriefInputRegistration {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for BriefInputRegistration {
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
        window.handle_input(
            &self.focus,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );
    }
}

fn catalog_read_label(error: &app_core::CommandReadError) -> &'static str {
    match error {
        app_core::CommandReadError::AuthorizationUnavailable
        | app_core::CommandReadError::AuthorizationDenied => "観測の許可がありません",
        app_core::CommandReadError::Superseded => "接続が更新されました。開き直してください",
        app_core::CommandReadError::CapacityExceeded => "読み取り上限に達しました",
        app_core::CommandReadError::Client(app_core::PublicationError::NotConnected) => {
            "ランタイムに接続できません"
        }
        app_core::CommandReadError::Client(app_core::PublicationError::Unauthorized) => {
            "カタログの読み取りが許可されていません"
        }
        app_core::CommandReadError::Client(_) => "ランタイムからカタログを取得できません",
    }
}

/// One classified command-receipt observation.
///
/// The variants never conflate local pending with a server rejection: a missing
/// receipt, an unconfirmed outcome, a denied read, an observed canonical effect
/// and a definitive rejection are separate states.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ReceiptObservation {
    /// The read was refused by the visibility fence.
    Denied,
    /// The client holds no retained receipt (positive "not retained" answer).
    NotRetained,
    /// The command is prepared or awaiting a response; no receipt yet.
    Pending,
    /// A receipt is expected but absent from the view.
    ReceiptMissing,
    /// Server receipt accepted the intent.
    Accepted {
        task_id: Option<desktop_protocol::TaskId>,
    },
    /// A canonical effect referenced the command; no receipt is needed.
    CanonicalObserved,
    /// Definitive server rejection with its explicit reason.
    Rejected {
        reason: Option<desktop_protocol::RejectReason>,
        message: Option<String>,
    },
    /// The command family is unsupported (stale recipe/capability).
    Unsupported,
    /// Definitive local/server failure.
    Failed,
    /// The outcome is unknown; never treated as rejection.
    Unknown,
}

fn classify_receipt(
    read_error: Option<&app_core::CommandReadError>,
    view: Option<&app_core::CommandReadView>,
) -> ReceiptObservation {
    if let Some(error) = read_error {
        return match error {
            // `AuthorizationUnavailable` means the binding has no answer yet
            // (the owner may still be awaiting verification), not a denial:
            // classifying it as denied would claim a rejection the Runtime
            // never made. The accepted receipt can still arrive later.
            app_core::CommandReadError::AuthorizationUnavailable => ReceiptObservation::Pending,
            app_core::CommandReadError::AuthorizationDenied => ReceiptObservation::Denied,
            _ => ReceiptObservation::Unknown,
        };
    }
    let Some(view) = view else {
        return ReceiptObservation::NotRetained;
    };
    match view.presentation {
        app_core::CommandPresentation::ReceiptAvailable => match &view.receipt {
            Some(receipt) => match receipt.state {
                desktop_protocol::ReceiptState::Accepted => ReceiptObservation::Accepted {
                    task_id: receipt.task_id.clone(),
                },
                desktop_protocol::ReceiptState::CanonicalReflected => {
                    ReceiptObservation::CanonicalObserved
                }
                desktop_protocol::ReceiptState::Rejected => ReceiptObservation::Rejected {
                    reason: receipt.reject_reason.clone(),
                    message: receipt.message.clone(),
                },
                desktop_protocol::ReceiptState::Unknown(_) => ReceiptObservation::Unknown,
            },
            None => ReceiptObservation::ReceiptMissing,
        },
        app_core::CommandPresentation::CanonicalEffectObserved => {
            ReceiptObservation::CanonicalObserved
        }
        app_core::CommandPresentation::Unsupported => ReceiptObservation::Unsupported,
        app_core::CommandPresentation::Prepared
        | app_core::CommandPresentation::AwaitingResponse => ReceiptObservation::Pending,
        app_core::CommandPresentation::OutcomeUnconfirmed => ReceiptObservation::Unknown,
        app_core::CommandPresentation::Failed => ReceiptObservation::Failed,
    }
}

/// Receipt-only lines painted under the Brief state label once accepted.
///
/// The canonical task reference is shown only when the accepted receipt carried
/// one; the read-only notice is the only other line. No task row is implied or
/// synthesized here — the task itself appears only through observation.
fn accepted_receipt_lines(state: &BriefState) -> Vec<String> {
    let BriefState::Accepted { task_id, .. } = state else {
        return Vec::new();
    };
    let mut lines = Vec::with_capacity(2);
    if let Some(task_id) = task_id {
        lines.push(format!("受付タスク: {task_id}"));
    }
    lines.push("受付済みのため編集できません".to_owned());
    lines
}

/// Classify the receipt view the observation publication already carries.
///
/// The submit path admits the command before the Runtime receipt exists, so the
/// immediate read can only answer "pending". The accepted receipt arrives later
/// on the observation subscription; applying it from the published view is what
/// paints the accepted state. An absent command entry is not a "not retained"
/// answer and never changes the form.
fn published_receipt_observation(
    state: &BriefState,
    command_id: &desktop_protocol::CommandId,
    view: Option<&app_core::CommandReadView>,
) -> Option<ReceiptObservation> {
    match state {
        // The acceptance is terminal, but a task reference the first receipt
        // lacked may still be completed by a later accepted answer. No other
        // answer (pending, denied, absent, unknown) reaches an accepted form.
        BriefState::Accepted {
            command_id: current,
            task_id: None,
        } if current == command_id => {
            let observation = classify_receipt(None, Some(view?));
            return matches!(
                observation,
                ReceiptObservation::Accepted { task_id: Some(_) }
            )
            .then_some(observation);
        }
        BriefState::Sent {
            command_id: current,
        }
        | BriefState::Unknown {
            command_id: current,
        } if current == command_id => {}
        _ => return None,
    }
    let observation = classify_receipt(None, Some(view?));
    match observation {
        ReceiptObservation::Pending | ReceiptObservation::ReceiptMissing => None,
        decided => Some(decided),
    }
}

fn reject_code(reason: &desktop_protocol::RejectReason) -> &'static str {
    match reason {
        desktop_protocol::RejectReason::ValidationFailed => "VALIDATION_FAILED",
        desktop_protocol::RejectReason::Unauthorized => "UNAUTHORIZED",
        desktop_protocol::RejectReason::Forbidden => "FORBIDDEN",
        desktop_protocol::RejectReason::RevisionConflict => "REVISION_CONFLICT",
        desktop_protocol::RejectReason::UnsupportedCommand => "UNSUPPORTED_COMMAND",
        desktop_protocol::RejectReason::CommandIdConflict => "COMMAND_ID_CONFLICT",
        desktop_protocol::RejectReason::InternalError => "INTERNAL_ERROR",
        desktop_protocol::RejectReason::Unknown(_) => "UNKNOWN_REJECTION",
    }
}

fn bounded_message(message: Option<&str>, fallback: &'static str) -> String {
    let Some(message) = message else {
        return fallback.to_owned();
    };
    let bounded: String = message
        .chars()
        .filter(|character| !character.is_control())
        .take(200)
        .collect();
    if bounded.trim().is_empty() {
        fallback.to_owned()
    } else {
        bounded
    }
}

impl Shell {
    /// Open the central Brief surface and load the authenticated catalog.
    pub(super) fn brief_open_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.brief_open {
            self.brief_scroll.scroll_to_top_of_item(0);
            self.brief_goal_focus.focus(window, cx);
            cx.notify();
            return;
        }
        if !crate::shell_modal_can_open(
            crate::ShellModal::Brief,
            self.brief_open,
            self.history_open,
            self.palette_open,
        ) {
            return;
        }
        self.brief_open = true;
        self.brief_form = ui_model::brief::BriefForm::new();
        self.brief_catalog_state = BriefCatalogState::Loading;
        self.brief_notice = None;
        self.brief_command = None;
        self.brief_catalog_epoch = None;
        self.brief_reset_field_inputs();
        self.brief_scroll.scroll_to_top_of_item(0);
        self.brief_goal_focus.focus(window, cx);
        self.load_brief_catalog(cx);
        cx.notify();
    }

    /// Close the Brief surface (local only; no command is issued).
    pub(super) fn brief_close_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.brief_open = false;
        self.brief_notice = None;
        self.brief_command = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn load_brief_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.handle.clone() else {
            self.brief_catalog_state = BriefCatalogState::Unavailable("観測が構成されていません");
            return;
        };
        self.brief_catalog_state = BriefCatalogState::Loading;
        self.brief_catalog_task = cx.spawn(async move |this, cx| {
            let result = handle.fetch_catalog().await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(document) => {
                        match ui_model::brief::BriefCatalog::from_authenticated(&document) {
                            Ok(catalog) => {
                                this.brief_catalog_epoch = catalog.server_epoch.clone();
                                this.brief_form.set_catalog(catalog);
                                this.brief_catalog_state = BriefCatalogState::Loaded;
                                this.brief_notice = None;
                            }
                            Err(_) => {
                                this.brief_catalog_state =
                                    BriefCatalogState::Unavailable("カタログを読み取れません");
                            }
                        }
                    }
                    Err(error) => {
                        this.brief_catalog_state =
                            BriefCatalogState::Unavailable(catalog_read_label(&error));
                    }
                }
                cx.notify();
            });
        });
    }

    /// Reload the catalog after a stale-recipe refusal (keeps the draft).
    pub(super) fn brief_reload_catalog(&mut self, cx: &mut Context<Self>) {
        if !self.brief_form.is_editable() {
            return;
        }
        self.load_brief_catalog(cx);
        cx.notify();
    }

    /// Server-scope capability denial for the create action, when one applies.
    ///
    /// The Runtime normally projects capabilities per run. A projected
    /// server-scope projection is authoritative for `CREATE_TASK`; a dangling
    /// reference, a scope mismatch or an ambiguous set fails closed. Absence is
    /// not an offer either, but the authenticated catalog remains the create
    /// authority for that pre-existing path, so it is not overridden here.
    fn brief_create_capability_denial(&self) -> Option<app_core::capability::CapabilityGate> {
        match self.authorized_text().map(|text| &text.create_capability) {
            None | Some(app_core::capability::CapabilityProjection::NotProjected) => None,
            Some(projection) => {
                let gate = projection.gate_command(&desktop_protocol::CommandOperation::CreateTask);
                (!gate.enabled).then_some(gate)
            }
        }
    }

    /// Validate and submit the Brief through the owner command path.
    pub(super) fn brief_submit(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.handle.clone() else {
            self.brief_notice = Some("観測が構成されていません".to_owned());
            cx.notify();
            return;
        };
        if self.brief_catalog_epoch.is_none() {
            self.brief_notice =
                Some("カタログのエポックが不明です。再読み込みしてください".to_owned());
            cx.notify();
            return;
        }
        if !matches!(self.brief_catalog_state, BriefCatalogState::Loaded) {
            self.brief_notice = Some("カタログの読み込みを待ってください".to_owned());
            cx.notify();
            return;
        }
        if let Some(gate) = self.brief_create_capability_denial() {
            self.brief_notice = Some(gate.reason.to_string());
            cx.notify();
            return;
        }
        let submission = match self.brief_form.request_submit() {
            Ok(submission) => submission,
            Err(error) => {
                self.brief_notice = Some(brief_validation_label(&error).to_owned());
                cx.notify();
                return;
            }
        };
        let submission_id = submission.command_id.clone();
        self.brief_command = Some(submission_id.clone());
        self.brief_notice = Some("送信中…".to_owned());
        let envelope = submission.into_envelope();
        let request = handle.request_create_task(envelope);
        self.brief_submit_task = cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(command_id) => {
                        // The channel admitted the intent; the receipt is still
                        // pending, so the state is Sent, not Unknown.
                        let _ = this.brief_form.on_sent(&command_id);
                        this.brief_notice = Some("送信済み — 受付票を確認してください".to_owned());
                        this.brief_check_receipt(cx);
                    }
                    Err(error) => {
                        // Local refusal: nothing was sent, so return to editing
                        // instead of claiming an unknown outcome.
                        let _ = this.brief_form.on_not_sent();
                        this.brief_command = None;
                        this.brief_notice = Some(brief_command_label(&error).to_owned());
                    }
                }
                cx.notify();
            });
        });
        cx.notify();
    }

    /// Read the retained receipt for the current create command.
    pub(super) fn brief_check_receipt(&mut self, cx: &mut Context<Self>) {
        let (Some(handle), Some(command_id)) = (self.handle.clone(), self.brief_command.clone())
        else {
            self.brief_notice = Some("確認できる受付票がありません".to_owned());
            cx.notify();
            return;
        };
        let read = handle.read_command(command_id.clone());
        self.brief_submit_task = cx.spawn(async move |this, cx| {
            let (view, read_error) = match read.await {
                Ok(authorized) => {
                    let mut found = None;
                    match authorized.read(|read| match read {
                        app_core::CommandRead::Found(view) => Some(view.clone()),
                        app_core::CommandRead::NotRetained => None,
                    }) {
                        Ok(tagged) => {
                            let _ = tagged.consume(|value| found = value.clone());
                            (found, None)
                        }
                        Err(_) => (None, Some(app_core::CommandReadError::Superseded)),
                    }
                }
                Err(error) => (None, Some(error)),
            };
            let observation = classify_receipt(read_error.as_ref(), view.as_ref());
            let _ = this.update(cx, |this, cx| {
                this.apply_receipt_observation(&command_id, observation);
                cx.notify();
            });
        });
        cx.notify();
    }

    /// Apply the command receipt carried by the current complete publication.
    ///
    /// The submit path admits the command before the Runtime receipt exists, so
    /// the immediate read can only answer "pending". The accepted receipt is
    /// published later on the observation subscription; applying it from that
    /// same publication is what paints the accepted state (and the canonical
    /// task reference when the receipt carries one). The task itself still
    /// appears only through observation; no task row is created here.
    ///
    /// Returns whether the form changed.
    pub(super) fn brief_apply_published_receipt(&mut self) -> bool {
        if !self.brief_open {
            return false;
        }
        let Some(command_id) = self.brief_command.clone() else {
            return false;
        };
        let Some(handle) = self.handle.clone() else {
            return false;
        };
        let Ok(lease) = handle.current() else {
            return false;
        };
        let mut view = None;
        if lease
            .read(|publication| {
                view = publication.command_statuses.get(&command_id).cloned();
            })
            .is_err()
        {
            return false;
        }
        let Some(observation) =
            published_receipt_observation(self.brief_form.state(), &command_id, view.as_ref())
        else {
            return false;
        };
        self.apply_receipt_observation(&command_id, observation);
        true
    }

    /// Apply one classified receipt observation without conflating local
    /// pending, unknown, denial or server rejection.
    fn apply_receipt_observation(
        &mut self,
        command_id: &desktop_protocol::CommandId,
        observation: ReceiptObservation,
    ) {
        if self.brief_command.as_ref() != Some(command_id) {
            return;
        }
        // An accepted receipt is definitive for its command. A late pending,
        // unknown, denied or canonical-effect answer must not replace (or
        // annotate) the painted acceptance; a newer accepted answer may still
        // fill a task reference the first one lacked.
        if matches!(self.brief_form.state(), BriefState::Accepted { .. })
            && !matches!(observation, ReceiptObservation::Accepted { .. })
        {
            return;
        }
        match observation {
            ReceiptObservation::Denied => {
                self.brief_notice =
                    Some("受付票を開示できません（観測の許可がありません）".to_owned());
            }
            ReceiptObservation::NotRetained => {
                let _ = self.brief_form.on_unknown(command_id);
                self.brief_notice = Some("受付票は保持されていません — 結果は不明です".to_owned());
            }
            ReceiptObservation::Pending | ReceiptObservation::ReceiptMissing => {
                self.brief_notice = Some("送信済み — 受付票を待っています".to_owned());
            }
            ReceiptObservation::Accepted { task_id } => {
                if self.brief_form.on_accepted(command_id, task_id) {
                    self.brief_notice = None;
                } else {
                    self.brief_notice = Some("この受付票は現在の提出には一致しません".to_owned());
                }
            }
            ReceiptObservation::CanonicalObserved => {
                if self.brief_form.on_accepted(command_id, None) {
                    self.brief_notice =
                        Some("実行結果が観測されました（受付票はありません）".to_owned());
                }
            }
            ReceiptObservation::Rejected { reason, message } => match reason {
                Some(desktop_protocol::RejectReason::UnsupportedCommand) => {
                    let _ = self.brief_form.on_stale_recipe(command_id);
                    self.brief_notice =
                        Some("レシピが利用できません。カタログを再読み込みしてください".to_owned());
                }
                Some(reason) => {
                    let code = reject_code(&reason);
                    let _ = self.brief_form.on_rejected(command_id, code);
                    self.brief_notice = Some(bounded_message(
                        message.as_deref(),
                        "コマンドは拒否されました",
                    ));
                }
                None => {
                    let _ = self.brief_form.on_rejected(command_id, "REJECTED");
                    self.brief_notice = Some(bounded_message(
                        message.as_deref(),
                        "コマンドは拒否されました",
                    ));
                }
            },
            ReceiptObservation::Unsupported => {
                let _ = self.brief_form.on_stale_recipe(command_id);
                self.brief_notice =
                    Some("コマンドが利用できません。カタログを再読み込みしてください".to_owned());
            }
            ReceiptObservation::Failed => {
                let _ = self.brief_form.on_rejected(command_id, "FAILED");
                self.brief_notice = Some("コマンドは失敗しました".to_owned());
            }
            ReceiptObservation::Unknown => {
                let _ = self.brief_form.on_unknown(command_id);
                self.brief_notice = Some(
                    "結果不明 — 受付票を確認するか、新しい提出として送り直してください".to_owned(),
                );
            }
        }
    }

    /// Cycle keyboard focus only inside the open Brief surface (focus trap).
    pub(super) fn brief_cycle_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        forward: bool,
    ) {
        if !self.brief_open {
            return;
        }
        let count = self.brief_focus_rows.len();
        if count == 0 {
            return;
        }
        let current = self
            .brief_focus_rows
            .iter()
            .position(|(handle, _)| handle.is_focused(window));
        let next = match (current, forward) {
            (Some(index), true) => (index + 1) % count,
            (Some(0), false) => count - 1,
            (Some(index), false) => index - 1,
            (None, _) => 0,
        };
        let (handle, row) = &self.brief_focus_rows[next];
        if next < 2 {
            self.brief_scroll.scroll_to_top_of_item(*row);
        } else {
            self.brief_scroll.scroll_to_item(*row);
        }
        handle.focus(window, cx);
        cx.notify();
    }

    /// Render the central Brief surface (hidden unless open).
    pub(super) fn brief_overlay(
        &mut self,
        palette: crate::contrast::Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.brief_open {
            return div().into_any_element();
        }
        let colors = palette.colors;
        let text_color = rgb(palette.readable(colors.text, colors.background));
        let muted = rgb(palette.readable(colors.muted_text, colors.background));
        let entity = cx.entity();
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_color(text_color)
                        .child("新しいタスク — クリエイティブ・ブリーフ"),
                )
                .child(
                    div()
                        .id("brief-close")
                        .role(Role::Button)
                        .aria_label("ブリーフを閉じる")
                        .px_3()
                        .py_1()
                        .border_1()
                        .border_color(rgb(colors.border))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.brief_close_surface(window, cx);
                        }))
                        .child("閉じる"),
                )
                .into_any_element(),
        );

        // Draft text is local; only recipe selection and submission depend on the catalog.
        let goal_row = children.len();
        children.push(
            div()
                .text_color(text_color)
                .child("目的・テーマ（必須・8000文字まで）")
                .into_any_element(),
        );
        let goal = SharedString::from(self.brief_form.goal());
        children.push(
            div()
                .id("brief-goal")
                .role(Role::TextInput)
                .aria_label("目的・テーマ")
                .aria_value(goal.clone())
                .track_focus(&self.brief_goal_focus)
                .relative()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .flex()
                .items_center()
                .px_2()
                .py_1()
                .border_1()
                .border_color(rgb(colors.border))
                .text_color(text_color)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.brief_focus_field(BriefCompositionField::Goal, window, cx);
                }))
                .child(div().w_full().min_w_0().child(if goal.is_empty() {
                    SharedString::from("何を達成するかを入力…")
                } else {
                    goal
                }))
                .child(div().absolute().size_full().child(BriefInputRegistration {
                    entity: entity.clone(),
                    focus: self.brief_goal_focus.clone(),
                }))
                .into_any_element(),
        );
        let direction_row = children.len();
        children.push(
            div()
                .text_color(text_color)
                .child("方向性・詳細内容（任意・8000文字まで）")
                .into_any_element(),
        );
        let direction = SharedString::from(self.brief_form.direction());
        children.push(
            div()
                .id("brief-direction")
                .role(Role::TextInput)
                .aria_label("方向性・詳細内容")
                .aria_value(direction.clone())
                .track_focus(&self.brief_direction_focus)
                .relative()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .flex()
                .items_center()
                .px_2()
                .py_1()
                .border_1()
                .border_color(rgb(colors.border))
                .text_color(text_color)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.brief_focus_field(BriefCompositionField::Direction, window, cx);
                }))
                .child(div().w_full().min_w_0().child(if direction.is_empty() {
                    SharedString::from("作風や盛り込みたい内容を入力…")
                } else {
                    direction
                }))
                .child(div().absolute().size_full().child(BriefInputRegistration {
                    entity,
                    focus: self.brief_direction_focus.clone(),
                }))
                .into_any_element(),
        );

        self.brief_focus_rows.clear();
        self.brief_focus_rows.extend([
            (self.brief_goal_focus.clone(), goal_row),
            (self.brief_direction_focus.clone(), direction_row),
        ]);
        if !matches!(self.brief_catalog_state, BriefCatalogState::Loaded) {
            self.brief_recipe_focus.clear();
        }
        let mut reload_row = None;
        match self.brief_catalog_state {
            BriefCatalogState::Idle | BriefCatalogState::Loading => {
                children.push(
                    div()
                        .text_color(muted)
                        .child("認証済みカタログを読み込んでいます…")
                        .into_any_element(),
                );
            }
            BriefCatalogState::Unavailable(label) => {
                children.push(
                    div()
                        .text_color(rgb(colors.danger_text))
                        .child(SharedString::from(label))
                        .into_any_element(),
                );
                reload_row = Some(children.len());
                children.push(
                    div()
                        .id("brief-reload")
                        .role(Role::Button)
                        .aria_label("カタログを再読み込み")
                        .track_focus(&self.brief_reload_focus)
                        .px_3()
                        .py_1()
                        .border_1()
                        .border_color(rgb(colors.border))
                        .on_click(cx.listener(|this, _, _, cx| this.brief_reload_catalog(cx)))
                        .child("再読み込み")
                        .into_any_element(),
                );
            }
            BriefCatalogState::Loaded => {}
        }
        if matches!(self.brief_catalog_state, BriefCatalogState::Loaded) {
            let can_submit = self
                .brief_form
                .catalog()
                .map(|catalog| catalog.can_submit)
                .unwrap_or(false);
            if !can_submit {
                let reasons = self
                    .brief_form
                    .catalog()
                    .map(|catalog| catalog.reason_codes.join(" / "))
                    .unwrap_or_default();
                children.push(
                    div()
                        .text_color(rgb(colors.danger_text))
                        .child(SharedString::from(if reasons.is_empty() {
                            "この環境ではタスクを作成できません（理由コードなし）".to_owned()
                        } else {
                            format!("この環境ではタスクを作成できません。理由: {reasons}")
                        }))
                        .into_any_element(),
                );
            }
            let recipes = self
                .brief_form
                .catalog()
                .map(|catalog| catalog.recipes.as_slice())
                .unwrap_or_default();
            let selected = self.brief_form.selected_recipe();
            children.push(
                div()
                    .text_color(text_color)
                    .child("レシピ")
                    .into_any_element(),
            );
            self.brief_recipe_focus
                .resize_with(recipes.len(), || cx.focus_handle());
            for (index, recipe) in recipes.iter().enumerate() {
                let focus = &self.brief_recipe_focus[index];
                self.brief_focus_rows.push((focus.clone(), children.len()));
                let active = selected == Some(index);
                let label = SharedString::from(recipe.label.clone());
                let focused = focus.is_focused(window);
                children.push(
                    div()
                        .id(("brief-recipe", index))
                        .role(Role::Button)
                        .aria_label(label.clone())
                        .aria_selected(active)
                        .track_focus(focus)
                        .px_2()
                        .py_1()
                        .border(if focused { px(2.) } else { px(1.) })
                        .border_color(rgb(if active || focused {
                            colors.focus
                        } else {
                            colors.border
                        }))
                        .text_color(text_color)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.brief_form.select_recipe(index) {
                                cx.notify();
                            }
                        }))
                        .child(label)
                        .into_any_element(),
                );
            }
            if let Some(index) = selected
                && let Some(catalog) = self.brief_form.catalog()
                && let Some(recipe) = catalog.recipes.get(index)
            {
                children.push(
                    div()
                        .text_color(muted)
                        .child(SharedString::from(recipe.constraint_summary.clone()))
                        .into_any_element(),
                );
                for parameter in &recipe.parameters {
                    let value = self
                        .brief_form
                        .effective_parameter(&parameter.id)
                        .map(|value| value.to_string())
                        .unwrap_or_default();
                    children.push(
                        div()
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "{}: {}（既定値・詳細編集は次のスライス）",
                                parameter.label, value
                            )))
                            .into_any_element(),
                    );
                }
            }
        }

        children.push(
            div()
                .id("brief-state")
                .role(Role::Label)
                .aria_label(self.brief_form.state_label())
                .aria_value(self.brief_form.state_label())
                .text_color(muted)
                .child(SharedString::from(self.brief_form.state_label()))
                .into_any_element(),
        );
        // The accepted receipt is a state label, not a task row: the canonical
        // task reference (when the receipt carries one) is exposed as text so
        // UIA and screen readers can read the accepted surface.
        for (index, line) in accepted_receipt_lines(self.brief_form.state())
            .into_iter()
            .enumerate()
        {
            let color = if line.starts_with("受付タスク: ") {
                text_color
            } else {
                muted
            };
            let accessible = SharedString::from(line);
            children.push(
                div()
                    .id(SharedString::from(format!("brief-receipt-{index}")))
                    .role(Role::Label)
                    .aria_label(accessible.clone())
                    .aria_value(accessible.clone())
                    .text_color(color)
                    .child(accessible)
                    .into_any_element(),
            );
        }
        let state = self.brief_form.state().clone();
        let busy = matches!(
            state,
            BriefState::Submitting { .. } | BriefState::Sent { .. }
        );
        if reload_row.is_none() && matches!(state, BriefState::StaleRecipe) {
            reload_row = Some(children.len());
            children.push(
                div()
                    .id("brief-stale-reload")
                    .role(Role::Button)
                    .aria_label("カタログを再読み込み")
                    .track_focus(&self.brief_reload_focus)
                    .px_3()
                    .py_1()
                    .border_1()
                    .border_color(rgb(colors.focus))
                    .on_click(cx.listener(|this, _, _, cx| this.brief_reload_catalog(cx)))
                    .child("カタログを再読み込み")
                    .into_any_element(),
            );
        }
        let validation = self.brief_form.validation_error();
        if let Some(error) = validation.as_ref()
            && !busy
        {
            children.push(
                div()
                    .text_color(rgb(colors.danger_text))
                    .child(SharedString::from(brief_validation_label(error)))
                    .into_any_element(),
            );
        }
        let mut actions: Vec<AnyElement> = Vec::new();
        let action_row = children.len();
        let recheck_row = self.brief_command.is_some().then_some(action_row);
        if recheck_row.is_some() {
            actions.push(
                div()
                    .id("brief-recheck")
                    .role(Role::Button)
                    .aria_label("受付票を再確認")
                    .track_focus(&self.brief_recheck_focus)
                    .px_3()
                    .py_1()
                    .border_1()
                    .border_color(rgb(colors.border))
                    .on_click(cx.listener(|this, _, _, cx| this.brief_check_receipt(cx)))
                    .child("受付票を確認")
                    .into_any_element(),
            );
        }
        let can_attempt = matches!(
            state,
            BriefState::Editing | BriefState::Unknown { .. } | BriefState::Rejected { .. }
        );
        let submit_row = (!matches!(state, BriefState::Sent { .. })).then_some(action_row);
        if submit_row.is_some() {
            let create_denial = self.brief_create_capability_denial();
            let enabled = can_attempt
                && !busy
                && self.handle.is_some()
                && self.brief_catalog_epoch.is_some()
                && matches!(self.brief_catalog_state, BriefCatalogState::Loaded)
                && self
                    .brief_form
                    .catalog()
                    .is_some_and(|catalog| catalog.can_submit)
                && create_denial.is_none()
                && validation.is_none();
            let disabled_reason = if self.handle.is_none() {
                "観測が構成されていません"
            } else if self.brief_catalog_epoch.is_none() {
                "カタログのエポックが不明です"
            } else if let Some(gate) = &create_denial {
                gate.reason.as_ref()
            } else if validation.is_some() {
                "入力内容を確認してください"
            } else if matches!(state, BriefState::StaleRecipe) {
                "カタログを再読み込みしてください"
            } else {
                "提出は現在できません"
            };
            let submit_focused = self.brief_submit_focus.is_focused(window);
            actions.push(
                div()
                    .id("brief-submit")
                    .role(Role::Button)
                    .aria_label(if enabled {
                        "タスクを作成"
                    } else {
                        "タスクを作成（無効）"
                    })
                    .track_focus(&self.brief_submit_focus)
                    .aria_description(SharedString::from(if enabled {
                        "入力した目的と方向性を新しいタスクとして登録します"
                    } else {
                        disabled_reason
                    }))
                    .when(enabled, |element| {
                        let mut element =
                            element.on_click(cx.listener(|this, _, _, cx| this.brief_submit(cx)));
                        if !submit_focused {
                            element = element
                                .hover(move |style| {
                                    crate::shell_style::interaction_hover(
                                        style,
                                        &colors,
                                        colors.button_face,
                                    )
                                })
                                .active(|style| style.opacity(0.88));
                        }
                        element
                    })
                    .px_3()
                    .py_1()
                    .border_1()
                    .border_color(rgb(if enabled {
                        colors.focus
                    } else {
                        colors.disabled_border
                    }))
                    .text_color(rgb(if enabled {
                        colors.text
                    } else {
                        colors.disabled
                    }))
                    .child(if busy {
                        "送信中"
                    } else {
                        "タスクを作成"
                    })
                    .into_any_element(),
            );
        }
        children.push(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .children(actions)
                .into_any_element(),
        );
        if let Some(notice) = self.brief_notice.clone() {
            children.push(
                div()
                    .text_color(rgb(colors.muted_text))
                    .child(SharedString::from(notice))
                    .into_any_element(),
            );
        }
        for (handle, row) in [
            (&self.brief_submit_focus, submit_row),
            (&self.brief_recheck_focus, recheck_row),
            (&self.brief_reload_focus, reload_row),
        ] {
            if let Some(row) = row {
                self.brief_focus_rows.push((handle.clone(), row));
            }
        }

        div()
            .id("brief-surface")
            .role(Role::Dialog)
            .aria_label("クリエイティブ・ブリーフ")
            .key_context("Brief")
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .items_start()
            .py_8()
            .px_4()
            .bg(rgb(colors.background))
            .track_focus(&self.brief_focus)
            .child(
                div()
                    .id("brief-content")
                    .w_full()
                    .max_w(px(680.))
                    .max_h(relative(1.))
                    .overflow_y_scroll()
                    .track_scroll(&self.brief_scroll)
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .bg(rgb(colors.raised_face))
                    .border_1()
                    .border_color(rgb(colors.border))
                    .children(children),
            )
            .into_any_element()
    }
}

fn brief_validation_label(error: &ui_model::brief::BriefValidationError) -> &'static str {
    use ui_model::brief::BriefValidationError as E;
    match error {
        E::CatalogUnavailable => "カタログがありません",
        E::CatalogNotSubmittable => "この環境では作成できません",
        E::NoRecipe => "レシピを選択してください",
        E::GoalRequired => "目的を入力してください",
        E::GoalTooLong => "目的が長すぎます",
        E::DirectionTooLong => "方向性が長すぎます",
        E::TooManyReferences => "参照画像が多すぎます",
        E::ReferencesUnsupported => "このレシピは参照画像を受け付けません",
        E::DuplicateReference => "同じ参照画像が重複しています",
        E::ParameterType { .. } => "パラメータの型が不正です",
        E::ReadOnlyParameter { .. } => "読み取り専用パラメータは変更できません",
        E::ParameterBounds { .. } => "パラメータが範囲外です",
        E::ParameterChoice { .. } => "選択肢にない値です",
        E::DecimalNotCanonical { .. } => "小数の形式が不正です",
        E::Submitting => "送信中です",
        E::EpochUnavailable => "カタログのエポックが不明です。再読み込みしてください",
        E::AwaitingReceipt => "送信済みの受付票を待っています",
        E::SubmissionUnavailable => "現在の状態では提出できません",
    }
}

fn brief_command_label(error: &app_core::CommandReadError) -> &'static str {
    match error {
        app_core::CommandReadError::AuthorizationUnavailable
        | app_core::CommandReadError::AuthorizationDenied => "観測の許可がありません",
        app_core::CommandReadError::Superseded => "接続が更新されました。開き直してください",
        app_core::CommandReadError::CapacityExceeded => "コマンド容量に達しました",
        app_core::CommandReadError::Client(app_core::PublicationError::NotConnected) => {
            "コマンド経路が接続されていません"
        }
        app_core::CommandReadError::Client(app_core::PublicationError::InvalidCommand(_)) => {
            "コマンドがローカルで拒否されました"
        }
        app_core::CommandReadError::Client(_) => "コマンドを送信できません",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui_model::brief::BriefValidationError;

    #[test]
    fn brief_validation_labels_are_closed_and_nonempty() {
        let all = [
            BriefValidationError::CatalogUnavailable,
            BriefValidationError::CatalogNotSubmittable,
            BriefValidationError::NoRecipe,
            BriefValidationError::GoalRequired,
            BriefValidationError::GoalTooLong,
            BriefValidationError::DirectionTooLong,
            BriefValidationError::TooManyReferences,
            BriefValidationError::ReferencesUnsupported,
            BriefValidationError::DuplicateReference,
            BriefValidationError::ParameterType { id: "p".to_owned() },
            BriefValidationError::ReadOnlyParameter { id: "p".to_owned() },
            BriefValidationError::ParameterBounds { id: "p".to_owned() },
            BriefValidationError::ParameterChoice { id: "p".to_owned() },
            BriefValidationError::DecimalNotCanonical { id: "p".to_owned() },
            BriefValidationError::Submitting,
        ];
        for error in all {
            assert!(!brief_validation_label(&error).is_empty());
        }
    }

    #[test]
    fn command_and_catalog_failures_have_fixed_labels() {
        use app_core::{CommandReadError, PublicationError};
        let failures = [
            CommandReadError::AuthorizationUnavailable,
            CommandReadError::AuthorizationDenied,
            CommandReadError::Superseded,
            CommandReadError::CapacityExceeded,
            CommandReadError::Client(PublicationError::Transport),
        ];
        for failure in failures {
            assert!(!catalog_read_label(&failure).is_empty());
            assert!(!brief_command_label(&failure).is_empty());
        }
        assert!(!catalog_read_label(&CommandReadError::Superseded).contains("token"));
    }
}

#[cfg(test)]
mod receipt_taxonomy_tests {
    use super::*;
    use app_core::{CommandPresentation, CommandReadView};

    fn view(presentation: CommandPresentation) -> CommandReadView {
        CommandReadView {
            presentation,
            receipt: None,
            issue: None,
        }
    }

    fn receipt(
        state: desktop_protocol::ReceiptState,
        reason: Option<desktop_protocol::RejectReason>,
    ) -> desktop_protocol::CommandReceipt {
        desktop_protocol::CommandReceipt {
            command_id: desktop_protocol::CommandId::generate(),
            operation: desktop_protocol::CommandOperation::CreateTask,
            state,
            task_id: None,
            accepted_at: None,
            reject_reason: reason,
            effect_refs: Vec::new(),
            dedupe_expires_at: None,
            message: Some("safe detail".to_owned()),
        }
    }

    #[test]
    fn every_receipt_answer_keeps_its_own_state() {
        assert_eq!(
            classify_receipt(Some(&app_core::CommandReadError::AuthorizationDenied), None),
            ReceiptObservation::Denied
        );
        assert_eq!(
            classify_receipt(
                Some(&app_core::CommandReadError::AuthorizationUnavailable),
                None
            ),
            ReceiptObservation::Pending,
            "a read still awaiting verification is pending, never a denial"
        );
        assert_eq!(
            classify_receipt(None, None),
            ReceiptObservation::NotRetained
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::Prepared))),
            ReceiptObservation::Pending
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::AwaitingResponse))),
            ReceiptObservation::Pending
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::ReceiptAvailable))),
            ReceiptObservation::ReceiptMissing
        );
        assert_eq!(
            classify_receipt(
                None,
                Some(&view(CommandPresentation::CanonicalEffectObserved))
            ),
            ReceiptObservation::CanonicalObserved
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::Unsupported))),
            ReceiptObservation::Unsupported
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::Failed))),
            ReceiptObservation::Failed
        );
        assert_eq!(
            classify_receipt(None, Some(&view(CommandPresentation::OutcomeUnconfirmed))),
            ReceiptObservation::Unknown
        );
    }

    #[test]
    fn accepted_and_rejected_receipts_are_distinguished() {
        let mut accepted = view(CommandPresentation::ReceiptAvailable);
        accepted.receipt = Some(receipt(desktop_protocol::ReceiptState::Accepted, None));
        assert_eq!(
            classify_receipt(None, Some(&accepted)),
            ReceiptObservation::Accepted { task_id: None }
        );

        let mut stale = view(CommandPresentation::ReceiptAvailable);
        stale.receipt = Some(receipt(
            desktop_protocol::ReceiptState::Rejected,
            Some(desktop_protocol::RejectReason::UnsupportedCommand),
        ));
        assert_eq!(
            classify_receipt(None, Some(&stale)),
            ReceiptObservation::Rejected {
                reason: Some(desktop_protocol::RejectReason::UnsupportedCommand),
                message: Some("safe detail".to_owned()),
            }
        );

        let mut validation = view(CommandPresentation::ReceiptAvailable);
        validation.receipt = Some(receipt(
            desktop_protocol::ReceiptState::Rejected,
            Some(desktop_protocol::RejectReason::ValidationFailed),
        ));
        assert_eq!(
            classify_receipt(None, Some(&validation)),
            ReceiptObservation::Rejected {
                reason: Some(desktop_protocol::RejectReason::ValidationFailed),
                message: Some("safe detail".to_owned()),
            }
        );
    }

    #[test]
    fn accepted_receipt_lines_paint_the_task_ref_only_when_the_receipt_carries_it() {
        let command_id = desktop_protocol::CommandId::generate();
        let task = desktop_protocol::TaskId::new("task-0123456789abcdef0123456789abcdef")
            .expect("task id");
        let accepted = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: Some(task.clone()),
        };
        assert_eq!(
            accepted_receipt_lines(&accepted),
            vec![
                format!("受付タスク: {task}"),
                "受付済みのため編集できません".to_owned(),
            ]
        );

        // A receipt without a task reference is still painted as accepted, but
        // it never invents a task row or a canonical task identity.
        let accepted_without_ref = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: None,
        };
        let lines = accepted_receipt_lines(&accepted_without_ref);
        assert_eq!(lines, vec!["受付済みのため編集できません".to_owned()]);
        assert!(
            !lines.iter().any(|line| line.contains("受付タスク")),
            "an absent task ref never renders a fabricated row"
        );

        assert!(accepted_receipt_lines(&BriefState::Sent { command_id }).is_empty());
    }

    #[test]
    fn a_published_accepted_receipt_is_applied_to_the_sent_brief() {
        let command_id = desktop_protocol::CommandId::generate();
        let task = desktop_protocol::TaskId::new("task-fedcba9876543210fedcba9876543210")
            .expect("task id");
        let mut accepted = view(CommandPresentation::ReceiptAvailable);
        let mut receipt = receipt(desktop_protocol::ReceiptState::Accepted, None);
        receipt.task_id = Some(task.clone());
        accepted.receipt = Some(receipt);

        // The submit-time read is pending; the publication later carries the
        // accepted receipt and its canonical task reference.
        let sent = BriefState::Sent {
            command_id: command_id.clone(),
        };
        assert_eq!(
            published_receipt_observation(&sent, &command_id, Some(&accepted)),
            Some(ReceiptObservation::Accepted {
                task_id: Some(task)
            })
        );
        assert_eq!(
            published_receipt_observation(&sent, &command_id, None),
            None,
            "an absent published entry is not a not-retained answer"
        );
        assert_eq!(
            published_receipt_observation(
                &sent,
                &command_id,
                Some(&view(CommandPresentation::AwaitingResponse))
            ),
            None,
            "a still-pending answer changes nothing"
        );

        // Once accepted, the same publication is only usable to complete a
        // missing task reference; an already painted reference is never
        // re-applied (the receipt view is captured again from the same value).
        let accepted_without_ref = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: None,
        };
        assert_eq!(
            published_receipt_observation(&accepted_without_ref, &command_id, Some(&accepted)),
            Some(ReceiptObservation::Accepted {
                task_id: accepted
                    .receipt
                    .as_ref()
                    .and_then(|receipt| receipt.task_id.clone())
            }),
            "a later accepted answer completes only the missing task reference"
        );
        let accepted_state = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: accepted
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.task_id.clone()),
        };
        assert_eq!(
            published_receipt_observation(&accepted_state, &command_id, Some(&accepted)),
            None,
            "an accepted form that already carries the reference is not re-applied"
        );

        // An answer for another command never touches this submission.
        let other = desktop_protocol::CommandId::generate();
        assert_eq!(
            published_receipt_observation(&sent, &other, Some(&accepted)),
            None
        );
    }

    #[test]
    fn a_restarted_publication_cannot_downgrade_an_accepted_receipt() {
        let command_id = desktop_protocol::CommandId::generate();
        let task = desktop_protocol::TaskId::new("task-accepted-terminal").expect("task id");
        let accepted = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: Some(task),
        };

        // After a reconnect the same publication may answer pending, carry no
        // entry for the command, or (on a revoked credential) be withheld
        // entirely. None of those answers is a downgrade signal for a form that
        // already carries the accepted receipt.
        assert_eq!(
            published_receipt_observation(
                &accepted,
                &command_id,
                Some(&view(CommandPresentation::AwaitingResponse))
            ),
            None,
            "a re-delivered pending answer never reaches an accepted form"
        );
        assert_eq!(
            published_receipt_observation(
                &accepted,
                &command_id,
                Some(&view(CommandPresentation::Prepared))
            ),
            None
        );
        assert_eq!(
            published_receipt_observation(&accepted, &command_id, None),
            None,
            "a withheld (revoked) publication exposes no command entry"
        );
        assert_eq!(
            published_receipt_observation(
                &accepted,
                &command_id,
                Some(&view(CommandPresentation::OutcomeUnconfirmed))
            ),
            None,
            "a re-delivered unknown answer never reaches an accepted form"
        );

        // A replayed accepted receipt never rewrites an already painted ref.
        let mut replayed = view(CommandPresentation::ReceiptAvailable);
        let mut replayed_receipt = receipt(desktop_protocol::ReceiptState::Accepted, None);
        replayed_receipt.task_id = Some(desktop_protocol::TaskId::new("task-other").expect("task"));
        replayed.receipt = Some(replayed_receipt);
        assert_eq!(
            published_receipt_observation(&accepted, &command_id, Some(&replayed)),
            None,
            "an accepted receipt with a reference is never rewritten"
        );
    }

    #[test]
    fn a_later_accepted_answer_completes_only_a_missing_task_reference() {
        let command_id = desktop_protocol::CommandId::generate();
        let task = desktop_protocol::TaskId::new("task-late-ref").expect("task id");
        let accepted_without_ref = BriefState::Accepted {
            command_id: command_id.clone(),
            task_id: None,
        };
        let mut accepted = view(CommandPresentation::ReceiptAvailable);
        let mut accepted_receipt = receipt(desktop_protocol::ReceiptState::Accepted, None);
        accepted_receipt.task_id = Some(task.clone());
        accepted.receipt = Some(accepted_receipt);

        assert_eq!(
            published_receipt_observation(&accepted_without_ref, &command_id, Some(&accepted)),
            Some(ReceiptObservation::Accepted {
                task_id: Some(task)
            }),
            "the acceptance stays terminal and only its missing reference is completed"
        );

        // Pending, a ref-less acceptance, a canonical-effect observation or an
        // absent entry complete nothing.
        assert_eq!(
            published_receipt_observation(
                &accepted_without_ref,
                &command_id,
                Some(&view(CommandPresentation::AwaitingResponse))
            ),
            None
        );
        let mut ref_less = view(CommandPresentation::ReceiptAvailable);
        ref_less.receipt = Some(receipt(desktop_protocol::ReceiptState::Accepted, None));
        assert_eq!(
            published_receipt_observation(&accepted_without_ref, &command_id, Some(&ref_less)),
            None,
            "an acceptance without a reference completes nothing"
        );
        assert_eq!(
            published_receipt_observation(
                &accepted_without_ref,
                &command_id,
                Some(&view(CommandPresentation::CanonicalEffectObserved))
            ),
            None
        );
        assert_eq!(
            published_receipt_observation(&accepted_without_ref, &command_id, None),
            None
        );
    }

    #[test]
    fn rejection_codes_are_explicit_for_every_reason() {
        use desktop_protocol::RejectReason;
        for reason in [
            RejectReason::ValidationFailed,
            RejectReason::Unauthorized,
            RejectReason::Forbidden,
            RejectReason::RevisionConflict,
            RejectReason::UnsupportedCommand,
            RejectReason::CommandIdConflict,
            RejectReason::InternalError,
        ] {
            assert!(!reject_code(&reason).is_empty());
        }
    }
}
