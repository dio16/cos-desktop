//! Bounded MP-IMG3 presentation of the admitted 8-bit RGB PNG class.
//!
//! The admitted class is the explicit square edge set [`FRAME_EDGES`] (320, 1024 and 2048
//! pixels); 2048 is the largest and keeps the original 2048×2048 pixel/byte ceiling. Decode,
//! generated-source work and RGBA→BGRA tile conversion run on GPUI's background executor. The
//! pinned GPUI accepts whole `RenderImage`s, so this path covers a frame with 512×512 images: each
//! packed row is 2,048 bytes (256-byte aligned) and each whole image is 1 MiB. A single
//! process-wide 2 MiB / 8.333 ms allowance admits at most two such images per period.
//!
//! `Window::paint_image` adds the whole image to that window's atlas and the scene. This module
//! counts only successful API calls as `paint_issued`; GPUI exposes no fence, Present completion,
//! or GPU-residency measurement here. Accordingly it never calls `complete_upload` and retains
//! the admitted CPU raster and `RenderImage` payloads. A frame is composed into the visible scene
//! only after every tile has been inserted for the owning window. Same-key users in that window
//! share the same frame and atlas IDs. GPUI's sprite atlas is per-window, so a prepared frame is
//! deliberately bound to its first painting window rather than duplicating uploads in another.
//!
//! Retained identities are bounded to two complete frames per process. Each retains its decoded
//! raster and packed tile payloads; the 64 MiB ceiling is CPU-side retention, not a ratified GPU
//! residency budget. Reaching it refuses new identities rather than dropping payloads or implying
//! GPU completion. Native transfer duration, completion, residency, and presentation remain
//! NOT_MEASURED.

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

use gpui::{
    AnyWindowHandle, BackgroundExecutor, Bounds, Corners, RenderImage, Task, Window, fill, point,
    px, rgb, size,
};
use image::{Frame, RgbaImage};
use media::{
    Cancellation, DecodeLimits, MediaError, RepresentationKey, RepresentationSource, UploadBudget,
    UploadIdentity, UploadPool, UploadRefusal, UploadStage, VerifiedRaster, admit_upload,
    decode_for_upload,
};

use crate::upload_budget::{MAX_SCHEDULE_TILES, TileSpan, rgba8_frame_bytes, schedule_tiles};

/// The explicit admitted square frame edges, from the media upload class.
pub const FRAME_EDGES: [u32; media::APPROVED_EDGES.len()] = media::APPROVED_EDGES;
/// The largest admitted frame edge: the original 2048×2048 pixel bound.
pub const FRAME_EDGE: u32 = media::MAX_APPROVED_EDGE;
/// Kept below the largest 120 Hz tile so each row is naturally aligned for the pinned upload APIs.
pub const TILE_EDGE: u32 = 512;
/// Conservative process-wide allowance, selected to fit the smaller active canon cap.
pub const PERIOD_UPLOAD_CAP_BYTES: u64 = 2 * 1024 * 1024;
/// The process-wide allowance period is 1/120 second, rounded down to the nanosecond.
pub const PERIOD_DURATION: Duration = Duration::from_nanos(8_333_333);
/// Tightly packed GPUI images are additionally required to have this aligned row pitch.
const ROW_PITCH_ALIGNMENT: u64 = 256;
/// Two frames retain 64 MiB total: decoded RGBA plus packed tile bytes for each.
const MAX_RETAINED_FRAMES: usize = 2;
/// Process-wide cap for payloads quarantined after an unproven transfer, across every device
/// generation. It matches the ratified 64 MiB staging/in-flight budget: once it is reached, new
/// work is refused rather than any unproven payload being released.
pub const PROCESS_QUARANTINE_CAP_BYTES: u64 = 64 * 1024 * 1024;
static QUARANTINE_CAPACITY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// Set the process-wide quarantine capacity before the service is first used.
///
/// The ratified default is PROCESS_QUARANTINE_CAP_BYTES; an operator or a probe may select a
/// smaller value so the boundary can be exercised. Returns false once it has been set.
pub fn set_quarantine_capacity(bytes: u64) -> bool {
    QUARANTINE_CAPACITY.set(bytes).is_ok()
}

/// The effective process-wide quarantine capacity.
pub fn quarantine_capacity() -> u64 {
    *QUARANTINE_CAPACITY.get_or_init(|| PROCESS_QUARANTINE_CAP_BYTES)
}
/// Bytes in the largest admitted frame (2048×2048 RGBA8): the per-frame charge ceiling.
const MAX_FRAME_RGBA8_BYTES: u64 = FRAME_EDGE as u64 * FRAME_EDGE as u64 * 4;
/// Staging/in-flight/resident ceiling per pool, unchanged from the original 2048-only class.
const STAGING_LIMIT_BYTES: u64 = MAX_FRAME_RGBA8_BYTES * MAX_RETAINED_FRAMES as u64;

static PROCESS_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static NEXT_FRAME_ORIGIN: AtomicU64 = AtomicU64::new(1);
static PROCESS_ALLOWANCE: LazyLock<Mutex<PeriodAllowance>> =
    LazyLock::new(|| Mutex::new(PeriodAllowance::default()));
static PROCESS_PREPARATION: LazyLock<PreparationQueue> = LazyLock::new(PreparationQueue::default);
static PROCESS_SERVICE: LazyLock<ImageUploadService> = LazyLock::new(|| ImageUploadService {
    inner: Arc::new(ServiceInner {
        state: Mutex::new(ServiceState::default()),
        window_frames: Mutex::new(std::collections::HashMap::new()),
        device_generation: AtomicU64::new(0),
    }),
});

/// Caller-owned source identity and current device generation for one admitted upload request.
#[derive(Clone, Debug)]
pub struct UploadRequest {
    pub key: RepresentationKey,
    pub source_revision: u64,
    pub device_generation: u64,
    /// The device generation observed by the caller when the request is made.
    pub current_device_generation: u64,
    pub decode_limits: DecodeLimits,
    /// Encoded input is bounded before `decode_for_upload` inspects it.
    pub max_encoded_bytes: usize,
}

/// Safe refusal categories for the reusable desktop image presentation path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageUploadError {
    Cancelled,
    PreparationBusy,
    /// A consumer still presents this frame; eviction would drop a live resource.
    ConsumersRemain,
    /// A paint callback holds the frame; eviction never frees a resource in use.
    PaintInProgress,
    /// The frame is not in this process registry (already evicted or never admitted).
    NotRetained,
    /// The frame's atlas entries belong to another window.
    NotOwnedByWindow,
    /// GPUI refused to remove an atlas entry.
    AtlasRelease,
    /// Quarantined payloads already occupy the process-wide quarantine allowance, so neither a
    /// new admission nor another in-flight release can be accepted.
    QuarantineBudgetExhausted {
        retained: u64,
        cap: u64,
    },
    StaleDeviceGeneration {
        requested: u64,
        current: u64,
    },
    SourceRevisionMismatch {
        key_revision: u64,
        requested: u64,
    },
    UnverifiableSourceRevision,
    /// The media presentation path received a local-provenance key, or the local path received
    /// a canonical artifact key; the two identities are never mixed.
    NotCanonicalMediaIdentity,
    EncodedInputTooLarge {
        actual: usize,
        maximum: usize,
    },
    Decode(MediaError),
    Admission(UploadRefusal),
    RetainedFrameLimit,
    InvalidRasterLayout,
    Allocation,
    InvalidEncodedInputLimit,
}

impl ImageUploadError {
    /// One user-facing sentence for a refused local preparation. The variant name stays in
    /// diagnostics; a picture surface states a state, not an enum (ADR-0015 Q13). The match is
    /// exhaustive so a new refusal cannot reach a surface unworded.
    pub fn limitation(&self) -> &'static str {
        match self {
            Self::Cancelled => "この画像の準備は取り消されました。",
            Self::PreparationBusy => "他の画像の準備中です。少し待ってから再試行してください。",
            Self::ConsumersRemain => "この画像はまだ他の表示が使用しています。",
            Self::PaintInProgress => "この画像は描画中のため解放できません。",
            Self::NotRetained => "この画像は保持されていません。",
            Self::NotOwnedByWindow => "この画像は別のウィンドウが所有しています。",
            Self::AtlasRelease => "この画像の解放に失敗しました。",
            Self::QuarantineBudgetExhausted { .. } => {
                "保持上限に達したため、この画像を保持できません。"
            }
            Self::StaleDeviceGeneration { .. } => {
                "表示先の世代が変わりました。画像を取得し直してください。"
            }
            Self::SourceRevisionMismatch { .. } => "要求した画像版と一致しません。",
            Self::UnverifiableSourceRevision => "画像版を確認できません。",
            Self::NotCanonicalMediaIdentity => {
                "メディア経路の画像識別子が正規の成果物識別子ではありません。"
            }
            Self::EncodedInputTooLarge { .. } => "画像データが許容上限を超えています。",
            Self::Decode(_) => "画像を復号できません。",
            Self::Admission(_) => "この画像は現在の保持状態と両立しないため表示できません。",
            Self::RetainedFrameLimit => "保持上限に達したため、この画像を保持できません。",
            Self::InvalidRasterLayout => "画像の形式が検証済みの範囲外です。",
            Self::Allocation => "画像の作業領域を確保できません。",
            Self::InvalidEncodedInputLimit => "画像の入力上限設定が不正です。",
        }
    }
}

impl std::fmt::Display for ImageUploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ImageUploadError {}

/// Progress returned by one paint callback. `CompleteInScene` means every tile was added to the
/// current GPUI scene; it is not GPU completion, residency or Present evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintStatus {
    Pending {
        issued_tiles: usize,
        tile_count: usize,
    },
    CompleteInScene {
        tile_count: usize,
    },
    Cancelled,
    StaleRevision {
        requested: u64,
        current: u64,
    },
    StaleDeviceGeneration {
        requested: u64,
        current: u64,
    },
    /// The native backend has no usable authoritative device (including unsupported backends).
    DeviceUnavailable,
    EmptyBounds,
    DifferentWindow,
    AdmissionUnavailable,
    /// The frame was evicted and must not be painted again.
    Evicted,
}

/// What one eviction actually released.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvictionOutcome {
    /// Window::drop_image calls made (one per tile). GPUI accepts a drop for an entry that does
    /// not exist, so this is a call count, not a proven removal count.
    pub drop_calls: usize,
    /// CPU payload bytes released because the admission had never begun a transfer.
    pub released_bytes: u64,
    /// CPU payload bytes left charged to the quarantine because a transfer had already begun and
    /// termination is not measurable. These stay reserved for the life of the process (or until a
    /// real device teardown can be proven, which this module does not have), and the process
    /// budget refuses new work instead of releasing them.
    pub quarantined_bytes: u64,
}

/// What a window-close sweep evicted and what it had to leave retained.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvictionSummary {
    pub evicted_frames: usize,
    /// Frames this window owns that could not be released in this sweep: a consumer still
    /// presents them, or a paint callback held them.
    pub skipped_frames: usize,
    pub drop_calls: usize,
    pub released_bytes: u64,
    pub quarantined_bytes: u64,
    /// Frames whose paint state was locked by a callback during the sweep: their owning window
    /// cannot be attributed safely, so they are reported separately instead of being charged to
    /// this window's skipped count.
    pub unattributed_frames: usize,
}

/// Read-only progress for one prepared identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameProgress {
    pub source_revision: u64,
    pub device_generation: u64,
    pub issued_tiles: usize,
    pub tile_count: usize,
    /// Number and bytes of packed CPU tiles retained for this frame.
    pub packed_tiles: usize,
    pub packed_bytes: u64,
    /// Decoder invocations and accepted preparation wait attributed to this exact entry.
    pub decode_calls: u64,
    pub preparation_queue_wait_nanos: u64,
    /// Whether a complete tile composition was added to the most recent valid GPUI scene.
    pub complete_in_scene: bool,
    pub cancelled_before_upload: bool,
}

/// Process-wide upload observations. These are admission/API-call counters, not GPU measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageUploadCounters {
    /// Service registry frames; pane backup claims and quarantine wrappers are counted separately.
    pub retained_frames: usize,
    /// Pane backup claims across all origins. Claims are not GPU references.
    pub backup_claims: usize,
    /// Distinct origins with one or more pane backup claims.
    pub backup_origins: usize,
    /// Service-owned quarantine wrappers for frames with recovery or unproven-transfer retention.
    pub quarantined_frames: usize,
    /// Upload pools currently registered by the service, across device generations.
    pub pool_count: usize,
    pub staging_reservation_bytes: u64,
    pub in_flight_reservation_bytes: u64,
    pub resident_reservation_bytes: u64,
    pub quarantined_staging_bytes: u64,
    pub quarantined_in_flight_bytes: u64,
    pub quarantined_resident_bytes: u64,
    /// Number of decoder invocations entered by this service.
    pub decode_calls: u64,
    /// Exact-identity frame reuses after content digest verification.
    pub reuse_calls: u64,
    /// Packed tile payload bytes across distinct tile caches retained by frames and quarantine.
    pub packed_retained_bytes: u64,
    /// Distinct decoded RGBA raster bytes across registered frames and quarantine, deduplicated by
    /// allocation identity. Does not measure GPU residency.
    pub decoded_retained_bytes: u64,
    /// CPU-side retained raster and packed payload bytes; not GPU residency.
    pub cpu_retained_bytes: u64,
    pub period_index: u128,
    pub reserved_bytes_this_period: u64,
    pub period_capacity_bytes: u64,
    /// Bytes in first successful `paint_image` calls for newly issued whole tiles.
    pub paint_issued_bytes: u64,
    pub paint_issued_tiles: u64,
    /// Repaint calls for tiles already issued in an earlier frame. Under the device-generation
    /// contract these are atlas cache hits; a real device loss advances the generation and makes
    /// the frame stale before it can repaint.
    pub repaint_calls: u64,
    /// Frames whose consumers all detached and whose atlas entries were released by eviction.
    pub evicted_frames: u64,
    /// Window::drop_image calls made by eviction (one per tile of every evicted frame); a call
    /// count, not a proven removal count.
    pub atlas_drop_calls: u64,
    /// CPU payload bytes released because the admission had never begun a transfer.
    pub released_payload_bytes: u64,
    /// Payload bytes currently quarantined across every device generation.
    pub quarantined_payload_bytes: u64,
    pub quarantine_capacity_bytes: u64,
    /// Attached consumers observed without blocking across registry and quarantined frames,
    /// deduplicated by consumer identity. A lower bound when `consumer_unknown_frames` is nonzero.
    pub consumers: usize,
    /// Service-owned frames whose consumer set could not be sampled because its paint state was
    /// locked. Registry and quarantine frames are both counted.
    pub consumer_unknown_frames: usize,
    /// Cumulative background queue wait; this is not UI latency.
    pub preparation_queue_wait_nanos: u64,
    pub preparation_queue_rejections: u64,
    pub preparation_queue_cancellations: u64,
}

#[derive(Default)]
struct PeriodAllowance {
    period_index: u128,
    reserved_bytes: u64,
    paint_issued_bytes: u64,
    paint_issued_tiles: u64,
    /// Repaint calls for tiles already issued; these are cache hits under the device-generation
    /// contract and are reported separately rather than charged to a period.
    repaint_calls: u64,
    /// At most one viewer tile is admitted per retained frame in the active process period.
    viewer_frames_with_tile: [Option<usize>; MAX_RETAINED_FRAMES],
}

impl PeriodAllowance {
    fn reserve(&mut self, period_index: u128, bytes: u64, frame: Option<usize>) -> bool {
        if bytes == 0 || bytes > PERIOD_UPLOAD_CAP_BYTES {
            return false;
        }
        if self.period_index != period_index {
            self.period_index = period_index;
            self.reserved_bytes = 0;
            self.viewer_frames_with_tile.fill(None);
        }
        if frame.is_some_and(|frame| self.viewer_frames_with_tile.contains(&Some(frame))) {
            return false;
        }
        let frame_slot = frame.and_then(|_| {
            self.viewer_frames_with_tile
                .iter()
                .position(Option::is_none)
        });
        if frame.is_some() && frame_slot.is_none() {
            return false;
        }
        let Some(total) = self.reserved_bytes.checked_add(bytes) else {
            return false;
        };
        if total > PERIOD_UPLOAD_CAP_BYTES {
            return false;
        }
        self.reserved_bytes = total;
        if let Some(slot) = frame_slot {
            self.viewer_frames_with_tile[slot] = frame;
        }
        true
    }

    fn note_paint_issued(&mut self, bytes: u64) {
        self.paint_issued_bytes = self.paint_issued_bytes.saturating_add(bytes);
        self.paint_issued_tiles = self.paint_issued_tiles.saturating_add(1);
    }

    fn note_repaint(&mut self, tiles: u64) {
        self.repaint_calls = self.repaint_calls.saturating_add(tiles);
    }
}
#[derive(Default)]
struct PreparationState {
    active: bool,
    next_ticket: u64,
    queue: VecDeque<u64>,
    wait_nanos: u64,
    rejections: u64,
    cancellations: u64,
}

#[derive(Default)]
struct PreparationQueue {
    state: Mutex<PreparationState>,
    changed: Condvar,
}

impl PreparationQueue {
    /// Acquire one preparation permit.
    ///
    /// A poisoned lock is recovered rather than propagated: it guards the
    /// preparation/paint bookkeeping, so a panic raised while unwinding would
    /// abort the process instead of dropping one frame's work. The queue's
    /// invariants are carried by the ticket/waiter fields, which recovery reads
    /// and rewrites under the same lock.
    fn acquire(&self, cancel: &Cancellation) -> Result<PreparationPermit<'_>, ImageUploadError> {
        let entered = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        if state.queue.len() >= 16 {
            state.rejections = state.rejections.saturating_add(1);
            return Err(ImageUploadError::PreparationBusy);
        }
        state.queue.push_back(ticket);
        loop {
            if cancel.is_cancelled() {
                state.queue.retain(|queued| *queued != ticket);
                state.cancellations = state.cancellations.saturating_add(1);
                self.changed.notify_all();
                return Err(ImageUploadError::Cancelled);
            }
            if !state.active && state.queue.front() == Some(&ticket) {
                state.queue.pop_front();
                state.active = true;
                let wait_nanos = entered.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                state.wait_nanos = state.wait_nanos.saturating_add(wait_nanos);
                return Ok(PreparationPermit {
                    queue: self,
                    wait_nanos,
                });
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .expect("preparation queue wait");
            state = next;
        }
    }
}

struct PreparationPermit<'a> {
    queue: &'a PreparationQueue,
    wait_nanos: u64,
}

impl Drop for PreparationPermit<'_> {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = false;
        self.queue.changed.notify_all();
    }
}

fn current_period_index() -> u128 {
    PROCESS_EPOCH.elapsed().as_nanos() / PERIOD_DURATION.as_nanos()
}

fn reserve_process_period(period_index: u128, bytes: u64, frame: Option<usize>) -> bool {
    PROCESS_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reserve(period_index, bytes, frame)
}

/// Whether this paint callback may still charge its own period.
///
/// One scene is one frame: if the process period rolled over while the callback was issuing
/// tiles, the remainder must wait for the next requested frame instead of spending the new
/// period's allowance inside the same scene.
fn period_still_current(paint_period: u128) -> bool {
    current_period_index() == paint_period
}

fn note_process_paint_issued(bytes: u64) {
    PROCESS_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_paint_issued(bytes);
}

fn note_process_repaint(tiles: u64) {
    PROCESS_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_repaint(tiles);
}

/// The one process-wide reusable admission/cache. Clones share its registry and period allowance.
#[derive(Clone)]
pub struct ImageUploadService {
    inner: Arc<ServiceInner>,
}

struct ServiceInner {
    state: Mutex<ServiceState>,
    /// Composed frames reported by each window's root view.
    window_frames: Mutex<std::collections::HashMap<u64, u64>>,
    device_generation: AtomicU64,
}

#[derive(Default)]
struct ServiceState {
    pools: Vec<(u64, Arc<UploadPool>)>,
    pending_transfers: Vec<PendingTransfer>,
    frames: Vec<Arc<PreparedImage>>,
    evicted_frames: u64,
    atlas_drop_calls: u64,
    released_payload_bytes: u64,
    quarantined_payload_bytes: u64,
    decode_calls: u64,
    reuse_calls: u64,
    /// Safe CPU inputs/tiles retained for recovery or unproven transfers, one owner per origin.
    quarantined_views: Vec<Arc<PreparedImage>>,
    /// Panes currently holding a reusable backup for an origin. The CPU owner cannot be released
    /// while any pane still holds those pixels, even if the service registry no longer lists them.
    backup_claims: std::collections::BTreeMap<u64, usize>,
}

struct PendingTransfer {
    complete: Box<dyn Fn() -> bool + Send + Sync>,
    pool: Arc<UploadPool>,
    frame: Arc<PreparedImage>,
    bytes: u64,
}

impl ServiceState {
    fn reap_transfers(&mut self) {
        if self.pending_transfers.is_empty() {
            return;
        }
        self.pending_transfers.retain(|pending| {
            let frame = &pending.frame;
            if !(pending.complete)()
                || self.backup_claims.contains_key(&frame.origin)
                || self.frames.iter().any(|other| other.origin == frame.origin)
            {
                return true;
            }
            let Ok(paint) = frame.paint_state.try_lock() else {
                return true;
            };
            if !paint.consumers.is_empty()
                || pending
                    .pool
                    .confirm_transfer_terminated(&frame.identity)
                    .is_err()
            {
                return true;
            }
            self.quarantined_payload_bytes -= pending.bytes;
            self.released_payload_bytes += pending.bytes;
            self.quarantined_views
                .retain(|held| !Arc::ptr_eq(held, frame));
            false
        });
        prune_idle_pools(self);
    }
}

impl ImageUploadService {
    /// Obtain the process-wide service. Separate panes/windows must share this value.
    pub fn global() -> Self {
        (*PROCESS_SERVICE).clone()
    }

    /// Generate/obtain encoded bytes, decode the approved class and build BGRA whole-image tiles
    /// on GPUI's background executor. The source callback also runs there and must observe cancel.
    pub fn prepare_generated(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        cancel: Cancellation,
        source: impl FnOnce(&Cancellation) -> Result<Arc<[u8]>, MediaError> + Send + 'static,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        self.prepare_with_mips(
            background,
            request,
            cancel,
            source,
            PreparationPolicy {
                minimum_mip: None,
                independent: false,
                identity: RequestSource::LocalOnly,
            },
        )
    }

    /// Decode the admitted source off-thread. Viewer tiles are prepared only for later viewport
    /// demand; preview-only restricts that demand to levels 2–4 without preparing detail.
    /// This does not widen source admission or establish large-image residency capability.
    pub fn prepare_view_generated(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        cancel: Cancellation,
        preview_only: bool,
        source: impl FnOnce(&Cancellation) -> Result<Arc<[u8]>, MediaError> + Send + 'static,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        self.prepare_with_mips(
            background,
            request,
            cancel,
            source,
            PreparationPolicy {
                minimum_mip: Some(if preview_only { 2 } else { 0 }),
                independent: false,
                identity: RequestSource::LocalOnly,
            },
        )
    }

    /// Prepares a distinct entry despite an identical retained identity (for resource comparison).
    pub fn prepare_view_independent_generated(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        cancel: Cancellation,
        preview_only: bool,
        source: impl FnOnce(&Cancellation) -> Result<Arc<[u8]>, MediaError> + Send + 'static,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        self.prepare_with_mips(
            background,
            request,
            cancel,
            source,
            PreparationPolicy {
                minimum_mip: Some(if preview_only { 2 } else { 0 }),
                independent: true,
                identity: RequestSource::LocalOnly,
            },
        )
    }

    fn prepare_with_mips(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        cancel: Cancellation,
        source: impl FnOnce(&Cancellation) -> Result<Arc<[u8]>, MediaError> + Send + 'static,
        policy: PreparationPolicy,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        let service = self.clone();
        background.spawn(async move {
            validate_request(&request, policy.identity)?;
            service.check_device_generation(request.device_generation)?;
            if cancel.is_cancelled() {
                return Err(ImageUploadError::Cancelled);
            }
            let _preparation = PROCESS_PREPARATION.acquire(&cancel)?;
            if cancel.is_cancelled() {
                return Err(ImageUploadError::Cancelled);
            }
            service.check_device_generation(request.device_generation)?;
            let encoded = match source(&cancel) {
                Ok(encoded) => encoded,
                Err(MediaError::Cancelled) => return Err(ImageUploadError::Cancelled),
                Err(error) => return Err(ImageUploadError::Decode(error)),
            };
            if cancel.is_cancelled() {
                return Err(ImageUploadError::Cancelled);
            }
            service.check_device_generation(request.device_generation)?;
            if encoded.len() > request.max_encoded_bytes {
                return Err(ImageUploadError::EncodedInputTooLarge {
                    actual: encoded.len(),
                    maximum: request.max_encoded_bytes,
                });
            }
            {
                let mut state = service
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.decode_calls = state.decode_calls.saturating_add(1);
            }
            let verified = decode_for_upload(&encoded, request.decode_limits, &cancel)
                .map_err(map_media_error)?;
            if cancel.is_cancelled() {
                return Err(ImageUploadError::Cancelled);
            }
            let identity = UploadIdentity {
                key: request.key,
                source_revision: request.source_revision,
                device_generation: request.device_generation,
                content_digest: verified.content_digest(),
            };
            let frame = service.prepare_verified(
                verified,
                identity,
                &cancel,
                policy.minimum_mip,
                policy.independent,
                None,
            )?;
            frame.decode_calls.fetch_add(1, Ordering::Relaxed);
            frame
                .preparation_queue_wait_nanos
                .fetch_add(_preparation.wait_nanos, Ordering::Relaxed);
            Ok(frame)
        })
    }

    /// The ordinary encoded-input convenience path; decoding and conversion remain background work.
    pub fn prepare_encoded(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        encoded: Arc<[u8]>,
        cancel: Cancellation,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        self.prepare_generated(background, request, cancel, move |_| Ok(encoded))
    }

    /// Media route: the documented equivalent of [`Self::prepare_encoded`] for a canonical
    /// artifact source.
    ///
    /// The encoded bytes were already admitted by `crates/media` under an authorized descriptor,
    /// and `request.key` carries the canonical artifact identity (`RepresentationSource::Artifact`)
    /// whose revision must equal `request.source_revision`. The same process preparation guard,
    /// decode admission, retention limits and background-only decode as the local route apply;
    /// only the identity check differs, because a canonical revision is not a local file revision.
    /// GPUI image payloads are still built by this service, never by `app-core`; the returned
    /// frame stays owned by this service.
    pub fn prepare_media(
        &self,
        background: &BackgroundExecutor,
        request: UploadRequest,
        cancel: Cancellation,
        preview_only: bool,
        encoded: Arc<[u8]>,
    ) -> Task<Result<Arc<PreparedImage>, ImageUploadError>> {
        self.prepare_with_mips(
            background,
            request,
            cancel,
            move |_| Ok(encoded),
            PreparationPolicy {
                minimum_mip: Some(if preview_only { 2 } else { 0 }),
                independent: false,
                identity: RequestSource::MediaArtifact,
            },
        )
    }

    /// Invalidate old GPU admissions without interpreting backend readiness as transfer completion.
    /// Safe immutable inputs remain charged and reusable; callers detach their own consumers.
    pub fn invalidate_device_generation(&self, generation: u64) {
        if self
            .inner
            .device_generation
            .fetch_max(generation, Ordering::AcqRel)
            >= generation
        {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for index in (0..state.frames.len()).rev() {
            if state.frames[index].identity.device_generation >= generation {
                continue;
            }
            let frame = state.frames.swap_remove(index);
            let mut paint = frame
                .paint_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            paint.complete_in_scene = false;
            paint.cancelled_before_upload = true;
            let admission = frame
                .admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut admission) = admission {
                if admission.stage() == UploadStage::Staged {
                    let _ = admission.release();
                } else {
                    state.quarantined_payload_bytes = state
                        .quarantined_payload_bytes
                        .saturating_add(admission.bytes());
                }
                // Drop retains any unproven transfer in its original pool.
            }
            drop(paint);
            retain_cpu_frame(&mut state, frame);
        }
        prune_idle_pools(&mut state);
    }

    /// Record that one pane now holds a reusable CPU backup for this origin.
    pub fn claim_backup(&self, origin: u64) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state.backup_claims.entry(origin).or_insert(0) += 1;
    }

    /// Withdraw one pane's claim. The CPU owner is released only with the last claim, so shared
    /// recovery pixels stay counted while any pane can still re-admit them.
    pub fn release_backup_claim(&self, origin: u64) -> bool {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(count) = state.backup_claims.get_mut(&origin) else {
                return false;
            };
            *count = count.saturating_sub(1);
            if *count > 0 {
                return false;
            }
            state.backup_claims.remove(&origin);
        }
        self.release_origin(origin)
    }

    /// Drop the retained CPU owner for one preparation origin that no pane references any more.
    ///
    /// A withdrawn, replaced or closed candidate must not keep its pixels and tiles occupying the
    /// CPU retention ceiling: that would refuse unrelated new images while nothing can ever show
    /// the old payload again. Unproven GPU transfer bytes stay charged in the quarantine ledger;
    /// only the reusable CPU allocation is released. A frame any consumer still references, or one
    /// whose tiles were already issued, is kept.
    pub fn release_origin(&self, origin: u64) -> bool {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .backup_claims
            .get(&origin)
            .is_some_and(|claims| *claims > 0)
        {
            return false;
        }
        let Some(index) = state
            .quarantined_views
            .iter()
            .position(|frame| frame.origin == origin)
        else {
            return false;
        };
        let frame = Arc::clone(&state.quarantined_views[index]);
        let paint = frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let referenced = !paint.consumers.is_empty() || paint.issued.iter().any(|issued| *issued);
        drop(paint);
        if referenced
            || state
                .frames
                .iter()
                .any(|retained| retained.origin == origin)
        {
            return false;
        }
        state.quarantined_views.remove(index);
        prune_idle_pools(&mut state);
        true
    }

    /// Rebind retained verified CPU data to a current device without decoding or copying pixels.
    /// GPU issuance remains lazy and uses the ordinary per-period/process admission limits.
    pub fn recover_frame(
        &self,
        previous: &Arc<PreparedImage>,
        device_generation: u64,
        cancel: &Cancellation,
    ) -> Result<Arc<PreparedImage>, ImageUploadError> {
        let previous = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .quarantined_views
            .iter()
            .find(|frame| frame.origin == previous.origin)
            .cloned()
            .unwrap_or_else(|| Arc::clone(previous));
        let verified = previous
            .source
            .clone()
            .ok_or(ImageUploadError::InvalidRasterLayout)?;
        self.prepare_verified(
            verified,
            UploadIdentity {
                device_generation,
                ..previous.identity.clone()
            },
            cancel,
            previous.has_mips.then_some(previous.first_mip),
            false,
            Some(&previous),
        )
    }

    fn check_device_generation(&self, requested: u64) -> Result<(), ImageUploadError> {
        let current = self.inner.device_generation.load(Ordering::Acquire);
        if current != 0 && requested != current {
            return Err(ImageUploadError::StaleDeviceGeneration { requested, current });
        }
        Ok(())
    }

    fn prepare_verified(
        &self,
        verified: VerifiedRaster,
        identity: UploadIdentity,
        cancel: &Cancellation,
        minimum_mip: Option<u8>,
        independent: bool,
        recovered: Option<&PreparedImage>,
    ) -> Result<Arc<PreparedImage>, ImageUploadError> {
        if cancel.is_cancelled() {
            return Err(ImageUploadError::Cancelled);
        }
        self.check_device_generation(identity.device_generation)?;
        // Only a source raster of an explicitly admitted edge is presentable. The class proof
        // carries the edge, so a mip derivative of a larger source (same class, smaller size) and
        // any raster the decoder mislabelled are refused instead of being tiled as a frame.
        let edge = verified.size().width();
        if edge != verified.size().height()
            || verified.class().edge() != edge
            || verified.raster().rgba.len() as u64 != rgba8_frame_bytes(edge)
        {
            return Err(ImageUploadError::InvalidRasterLayout);
        }
        let frame_bytes = rgba8_frame_bytes(edge);
        // Preview mode asks for mip level 2, but a small admitted edge has no tile-addressable
        // level there (320 >> 2 = 80 rows are not 256-byte aligned). Lower the requested level
        // until the frame's own geometry can actually be tiled; 1024/2048 keep level 2.
        let minimum_mip = minimum_mip.map(|level| finest_tile_level(edge, level));
        let mips = minimum_mip.is_some();
        let origin = recovered.map(|previous| previous.origin);
        // One process-wide admission decision: live staging/in-flight reservations of **every**
        // generation plus the quarantine ledger are summed under the service lock, and the
        // admission itself happens inside that lock, so two generations cannot each pass a
        // per-pool check and together exceed the process budget.
        let admission = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.check_device_generation(identity.device_generation)?;
            state.reap_transfers();
            if let Some(origin) = origin
                && let Some(existing) = state
                    .frames
                    .iter()
                    .find(|frame| frame.identity == identity && frame.origin == origin)
                    .cloned()
            {
                state.reuse_calls = state.reuse_calls.saturating_add(1);
                return Ok(existing);
            }
            if !independent
                && recovered.is_none()
                && let Some(existing) = state
                    .frames
                    .iter()
                    .find(|frame| frame.identity == identity)
                    .cloned()
            {
                if (mips && !existing.has_mips) || existing.first_mip > minimum_mip.unwrap_or(0) {
                    return Err(ImageUploadError::InvalidRasterLayout);
                }
                state.reuse_calls = state.reuse_calls.saturating_add(1);
                return Ok(existing);
            }
            // A recovery re-admits a payload this service already owns: it adds a
            // generation-specific view, not another CPU frame, so the whole-frame ceiling must
            // not refuse it. The CPU-bytes ceiling below still applies to genuinely new payloads.
            let source_retained =
                state
                    .frames
                    .iter()
                    .chain(&state.quarantined_views)
                    .any(|frame| {
                        frame
                            .source
                            .as_ref()
                            .is_some_and(|source| std::ptr::eq(source.raster(), verified.raster()))
                    });
            if state.frames.len() >= MAX_RETAINED_FRAMES && !source_retained {
                return Err(ImageUploadError::RetainedFrameLimit);
            }
            // Count actual raster and packed-tile owners before extending the viewer pyramid. The
            // whole-frame route keeps its pool-level refusal so its bounded-refusal evidence is
            // unchanged; only a viewer frame (or an existing mip owner) uses this CPU ceiling.
            if mips
                || !state.quarantined_views.is_empty()
                || state.frames.iter().any(|frame| frame.has_mips)
            {
                let incoming = if source_retained { 0 } else { frame_bytes }
                    + if recovered.is_some() || mips {
                        0
                    } else {
                        frame_bytes
                    };
                if retained_bytes(&state).cpu.saturating_add(incoming) > STAGING_LIMIT_BYTES * 2 {
                    return Err(ImageUploadError::RetainedFrameLimit);
                }
            }
            prune_idle_pools(&mut state);
            // Per-category totals across **every** generation. A pool's own limit is per pool, so
            // without this sum two generations could each hold 32 MiB under a 64 MiB budget. The
            // quarantine ledger is tracked separately; its payloads are already the stuck bytes of
            // their pools, so adding it here would double count them.
            let mut staging_total = 0u64;
            let mut in_flight_total = 0u64;
            for (_, pool) in &state.pools {
                let usage = pool.usage();
                staging_total = staging_total
                    .saturating_add(usage.staging)
                    .saturating_add(usage.staging_stuck);
                in_flight_total = in_flight_total
                    .saturating_add(usage.in_flight)
                    .saturating_add(usage.in_flight_stuck);
            }
            let capacity = quarantine_capacity();
            if let Some(retained) = budget_breach(
                staging_total,
                in_flight_total,
                state.quarantined_payload_bytes,
                capacity,
                frame_bytes,
            ) {
                return Err(ImageUploadError::QuarantineBudgetExhausted {
                    retained,
                    cap: capacity,
                });
            }
            let pool = if independent || recovered.is_some() {
                let pool = UploadPool::new(UploadBudget {
                    staging_bytes: STAGING_LIMIT_BYTES,
                    in_flight_bytes: STAGING_LIMIT_BYTES,
                    resident_bytes: STAGING_LIMIT_BYTES,
                });
                state
                    .pools
                    .push((identity.device_generation, Arc::clone(&pool)));
                pool
            } else {
                state
                    .pools
                    .iter()
                    .find(|(generation, _)| *generation == identity.device_generation)
                    .map(|(_, pool)| Arc::clone(pool))
                    .unwrap_or_else(|| {
                        let pool = UploadPool::new(UploadBudget {
                            staging_bytes: STAGING_LIMIT_BYTES,
                            in_flight_bytes: STAGING_LIMIT_BYTES,
                            resident_bytes: STAGING_LIMIT_BYTES,
                        });
                        state
                            .pools
                            .push((identity.device_generation, Arc::clone(&pool)));
                        pool
                    })
            };
            admit_upload(
                &verified,
                identity.clone(),
                identity.device_generation,
                &pool,
                cancel,
            )
            .map_err(ImageUploadError::Admission)?
        };
        let tiles = if let Some(previous) = recovered {
            Arc::clone(
                &previous
                    .paint_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tiles,
            )
        } else {
            Arc::new(Mutex::new(if mips {
                Vec::new()
            } else {
                build_tiles(&verified, cancel, 0, None)?
            }))
        };
        if cancel.is_cancelled() {
            return Err(ImageUploadError::Cancelled);
        }
        let issued = vec![
            false;
            tiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
        ];
        let prepared = Arc::new(PreparedImage {
            identity,
            decode_calls: AtomicU64::new(0),
            preparation_queue_wait_nanos: AtomicU64::new(0),
            source: Some(verified),
            edge,
            origin: origin.unwrap_or_else(|| NEXT_FRAME_ORIGIN.fetch_add(1, Ordering::Relaxed)),
            has_mips: mips,
            first_mip: minimum_mip.unwrap_or(0),
            admission: Mutex::new(Some(admission)),
            paint_state: Mutex::new(PaintState {
                issued,
                tiles,
                ..PaintState::default()
            }),
        });

        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_device_generation(prepared.identity.device_generation)?;
        if recovered.is_some()
            && let Some(existing) = state
                .frames
                .iter()
                .find(|frame| {
                    frame.identity == prepared.identity && frame.origin == prepared.origin
                })
                .cloned()
        {
            state.reuse_calls = state.reuse_calls.saturating_add(1);
            return Ok(existing);
        }
        if !independent
            && recovered.is_none()
            && let Some(existing) = state
                .frames
                .iter()
                .find(|frame| frame.identity == prepared.identity)
                .cloned()
        {
            state.reuse_calls = state.reuse_calls.saturating_add(1);
            return Ok(existing);
        }
        // Same rule as the admission gate: a recovered frame is a generation view over pixels the
        // service already owns, so it does not consume a new CPU frame slot.
        let source_retained = state
            .frames
            .iter()
            .chain(&state.quarantined_views)
            .any(|frame| {
                frame.source.as_ref().is_some_and(|source| {
                    prepared
                        .source
                        .as_ref()
                        .is_some_and(|own| std::ptr::eq(source.raster(), own.raster()))
                })
            });
        if state.frames.len() >= MAX_RETAINED_FRAMES && !source_retained {
            return Err(ImageUploadError::RetainedFrameLimit);
        }
        state.frames.push(Arc::clone(&prepared));
        Ok(prepared)
    }
    /// Prepare only this viewport's missing complete tiles, never on the input/paint thread.
    pub(crate) fn prepare_visible(
        &self,
        background: &BackgroundExecutor,
        frame: Arc<PreparedImage>,
        demand: TileDemand,
        cancel: Cancellation,
    ) -> Task<Result<(), ImageUploadError>> {
        let service = self.clone();
        background.spawn(async move { service.prepare_visible_now(&frame, &demand, &cancel) })
    }

    fn prepare_visible_now(
        &self,
        frame: &Arc<PreparedImage>,
        demand: &TileDemand,
        cancel: &Cancellation,
    ) -> Result<(), ImageUploadError> {
        if cancel.is_cancelled() {
            return Err(ImageUploadError::Cancelled);
        }
        self.check_device_generation(frame.identity.device_generation)?;
        let _preparation = PROCESS_PREPARATION.acquire(cancel)?;
        frame
            .preparation_queue_wait_nanos
            .fetch_add(_preparation.wait_nanos, Ordering::Relaxed);
        let source = frame
            .source
            .as_ref()
            .ok_or(ImageUploadError::InvalidRasterLayout)?;
        let missing = {
            let state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.check_device_generation(frame.identity.device_generation)?;
            if !state
                .frames
                .iter()
                .any(|retained| Arc::ptr_eq(retained, frame))
            {
                return Err(ImageUploadError::NotRetained);
            }
            let missing = {
                let paint = frame
                    .paint_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tiles = paint
                    .tiles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                demand
                    .spans
                    .iter()
                    .copied()
                    .filter(|span| {
                        !tiles
                            .iter()
                            .any(|tile| tile.level == demand.level && tile.span == *span)
                    })
                    .collect::<Vec<_>>()
            };
            let incoming = missing.iter().try_fold(0u64, |sum, span| {
                tile_transfer_layout(*span).map(|(_, bytes)| sum.saturating_add(bytes))
            })?;
            if retained_bytes(&state).cpu.saturating_add(incoming) > STAGING_LIMIT_BYTES * 2 {
                return Err(ImageUploadError::RetainedFrameLimit);
            }
            missing
        };
        if missing.is_empty() {
            return Ok(());
        }
        let mip = source.mip(demand.level, cancel).map_err(map_media_error)?;
        let tiles = build_tiles(&mip, cancel, demand.level, Some(&missing))?;
        let service = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_device_generation(frame.identity.device_generation)?;
        if cancel.is_cancelled() {
            return Err(ImageUploadError::Cancelled);
        }
        if !service
            .frames
            .iter()
            .any(|retained| Arc::ptr_eq(retained, frame))
        {
            return Err(ImageUploadError::NotRetained);
        }
        let mut paint = frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = {
            let mut cached = paint
                .tiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cached.extend(tiles);
            cached.len()
        };
        paint.issued.resize(count, false);
        Ok(())
    }

    /// Share an already prepared exact identity without decoding or creating new atlas images.
    pub fn reuse(&self, identity: &UploadIdentity) -> Option<Arc<PreparedImage>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frames
            .iter()
            .find(|frame| frame.identity == *identity)
            .cloned()
    }

    /// Attach one live consumer to a retained frame.
    ///
    /// The registry check and the consumer insertion happen under the same service lock that
    /// `evict` takes, so a concurrent eviction can never remove the frame between the check and
    /// the registration. Returns `false` when the frame is no longer retained (already evicted) —
    /// a consumer never resurrects a released resource.
    pub fn attach(
        &self,
        frame: &Arc<PreparedImage>,
        consumer: ConsumerId,
        window: Option<AnyWindowHandle>,
    ) -> bool {
        let service = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .check_device_generation(frame.identity.device_generation)
            .is_err()
        {
            return false;
        }
        if !service
            .frames
            .iter()
            .any(|candidate| Arc::ptr_eq(candidate, frame))
        {
            return false;
        }
        let mut paint_state = frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(window) = window {
            match paint_state.owner_window {
                Some(owner) if owner != window => return false,
                _ => paint_state.owner_window = Some(window),
            }
        }
        // Re-attaching the same consumer is idempotent: the frame is retained and that consumer
        // already owns it, so the call reports success rather than a spurious failure.
        paint_state.consumers.insert(consumer);
        true
    }

    /// Detach one consumer. Returns whether this consumer was attached.
    pub fn detach(&self, frame: &Arc<PreparedImage>, consumer: ConsumerId) -> bool {
        frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .consumers
            .remove(&consumer)
    }

    /// How many consumers currently present this frame.
    pub fn consumers(&self, frame: &Arc<PreparedImage>) -> usize {
        frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .consumers
            .len()
    }

    /// Release a frame whose consumers have all detached.
    ///
    /// The caller must have stopped presenting it: this removes the window's atlas entries and
    /// drops the admission. A payload that never began a transfer is released; one whose transfer
    /// already began is quarantined and **stays charged** because no completion signal exists, and
    /// eviction never asserts termination. The process budget refuses new work at the cap.
    ///
    /// The previously painted scene may still reference a removed sprite until the next frame is
    /// composed; that is why eviction is a caller decision taken *after* the frame stopped being
    /// presented, not a replacement for switching the surface first.
    pub fn evict(
        &self,
        frame: &Arc<PreparedImage>,
        window: &mut Window,
    ) -> Result<EvictionOutcome, ImageUploadError> {
        let mut service = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        service.reap_transfers();
        if !service
            .frames
            .iter()
            .any(|candidate| Arc::ptr_eq(candidate, frame))
        {
            return Err(ImageUploadError::NotRetained);
        }
        let mut paint_state = match frame.paint_state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(ImageUploadError::PaintInProgress);
            }
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if !paint_state.consumers.is_empty() {
            return Err(ImageUploadError::ConsumersRemain);
        }
        let mut outcome = EvictionOutcome::default();
        // A payload whose transfer already began cannot be released safely, so eviction is refused
        // before any atlas entry is dropped once the process-wide quarantine is full.
        if let Some(admission) = frame
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && admission.stage() != UploadStage::Staged
        {
            let retained = service.quarantined_payload_bytes;
            let bytes = admission.bytes();
            if retained.saturating_add(bytes) > quarantine_capacity() {
                return Err(ImageUploadError::QuarantineBudgetExhausted {
                    retained,
                    cap: quarantine_capacity(),
                });
            }
        }
        if let Some(owner) = paint_state.owner_window {
            if owner != window.window_handle() {
                return Err(ImageUploadError::NotOwnedByWindow);
            }
            for tile in paint_state
                .tiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
            {
                window
                    .drop_image(Arc::clone(&tile.image))
                    .map_err(|_| ImageUploadError::AtlasRelease)?;
                outcome.drop_calls = outcome.drop_calls.saturating_add(1);
            }
        }
        paint_state.complete_in_scene = false;
        let mut admission = frame
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut admitted) = admission.take() {
            let bytes = admitted.bytes();
            if admitted.stage() == UploadStage::Staged {
                if admitted.release().is_ok() {
                    outcome.released_bytes = bytes;
                }
            } else {
                // Removing tiles is not completion. Only the original atlas can
                // witness its submissions. If no marker exists, retain the charge.
                if paint_state.owner_window.is_some()
                    && admitted.stage() == UploadStage::Uploading
                    && let Some(complete) = window.transfer_marker()
                {
                    service.pending_transfers.push(PendingTransfer {
                        complete,
                        pool: admitted.owning_pool(),
                        frame: Arc::clone(frame),
                        bytes,
                    });
                }
                drop(admitted);
                outcome.quarantined_bytes = bytes;
                service.quarantined_payload_bytes =
                    service.quarantined_payload_bytes.saturating_add(bytes);
                retain_cpu_frame(&mut service, Arc::clone(frame));
            }
        }
        drop(admission);
        service
            .frames
            .retain(|candidate| !Arc::ptr_eq(candidate, frame));
        PROCESS_ALLOWANCE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewer_frames_with_tile
            .iter_mut()
            .for_each(|entry| {
                if *entry == Some(Arc::as_ptr(frame) as usize) {
                    *entry = None;
                }
            });
        service.evicted_frames = service.evicted_frames.saturating_add(1);
        service.atlas_drop_calls = service
            .atlas_drop_calls
            .saturating_add(outcome.drop_calls as u64);
        service.released_payload_bytes = service
            .released_payload_bytes
            .saturating_add(outcome.released_bytes);
        drop(paint_state);
        prune_idle_pools(&mut service);
        Ok(outcome)
    }

    /// Evict every frame this window owns that has no remaining consumer.
    ///
    /// Window close calls this before the platform destroys the atlas. A frame another window owns
    /// is not this sweep's resource. A frame this window owns while a consumer still presents it is
    /// **counted as skipped** rather than silently ignored, so a close can never strand a resource
    /// without a number that says so; the caller must detach its own consumers before closing.
    pub fn evict_owned_by(&self, window: &mut Window) -> EvictionSummary {
        let handle = window.window_handle();
        let (candidates, blocked, unattributed): (Vec<Arc<PreparedImage>>, usize, usize) = {
            let service = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut candidates = Vec::new();
            let mut blocked = 0usize;
            let mut unattributed = 0usize;
            for frame in &service.frames {
                let Ok(state) = frame.paint_state.try_lock() else {
                    unattributed = unattributed.saturating_add(1);
                    continue;
                };
                if state.owner_window != Some(handle) {
                    continue;
                }
                if state.consumers.is_empty() {
                    candidates.push(Arc::clone(frame));
                } else {
                    blocked = blocked.saturating_add(1);
                }
            }
            (candidates, blocked, unattributed)
        };
        let mut summary = EvictionSummary {
            skipped_frames: blocked,
            unattributed_frames: unattributed,
            ..EvictionSummary::default()
        };
        for frame in candidates {
            match self.evict(&frame, window) {
                Ok(outcome) => {
                    summary.evicted_frames = summary.evicted_frames.saturating_add(1);
                    summary.drop_calls = summary.drop_calls.saturating_add(outcome.drop_calls);
                    summary.released_bytes = summary
                        .released_bytes
                        .saturating_add(outcome.released_bytes);
                    summary.quarantined_bytes = summary
                        .quarantined_bytes
                        .saturating_add(outcome.quarantined_bytes);
                }
                Err(_) => summary.skipped_frames = summary.skipped_frames.saturating_add(1),
            }
        }
        summary
    }

    /// Release a prepared frame only if no whole image was ever passed to GPUI. Once `paint_image`
    /// was entered, transfer completion is not observable and the frame must remain retained
    /// until it is evicted after its last consumer detaches.
    pub fn discard_unpainted(&self, frame: &Arc<PreparedImage>) -> bool {
        let mut service = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut paint_state = frame
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A shared frame is released only after its last consumer detaches: the same ownership
        // rule guards every release path, not only `evict`.
        if !paint_state.consumers.is_empty() {
            return false;
        }
        if paint_state.issued.iter().any(|issued| *issued) || paint_state.cancelled_before_upload {
            return false;
        }
        let mut admission = frame
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(admission) = admission.as_mut() else {
            return false;
        };
        if admission.stage() != UploadStage::Staged || admission.release().is_err() {
            return false;
        }
        paint_state.cancelled_before_upload = true;
        service
            .frames
            .retain(|candidate| !Arc::ptr_eq(candidate, frame));
        PROCESS_ALLOWANCE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewer_frames_with_tile
            .iter_mut()
            .for_each(|entry| {
                if *entry == Some(Arc::as_ptr(frame) as usize) {
                    *entry = None;
                }
            });
        prune_idle_pools(&mut service);
        true
    }

    /// Return bounded admission and paint-call counters. Resident fields are reservations only;
    /// none of these fields measures GPU memory or completion.
    /// Records one composed frame for `window`. Only a window root reports this, so one report is
    /// one frame however many viewers paint inside it. A closed pane composes nothing, so this is
    /// the release proof it cannot produce itself.
    pub fn note_composed_frame(&self, window: u64) -> u64 {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reap_transfers();
        let mut frames = self
            .inner
            .window_frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = frames.entry(window).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Forgets a window's frame ledger. Called at window teardown, after the window's frames are
    /// handled, so a long-lived process does not accumulate one entry per created window.
    pub fn forget_window(&self, window: u64) {
        let mut frames = self
            .inner
            .window_frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        frames.remove(&window);
    }

    /// Composed frames observed for `window` so far.
    pub fn composed_frames(&self, window: u64) -> u64 {
        let frames = self
            .inner
            .window_frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        frames.get(&window).copied().unwrap_or(0)
    }

    pub fn counters(&self) -> ImageUploadCounters {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut staging = 0u64;
        let mut in_flight = 0u64;
        let mut resident = 0u64;
        let mut staging_stuck = 0u64;
        let mut in_flight_stuck = 0u64;
        let mut resident_stuck = 0u64;
        for (_, pool) in &state.pools {
            let usage = pool.usage();
            staging = staging.saturating_add(usage.staging);
            in_flight = in_flight.saturating_add(usage.in_flight);
            resident = resident.saturating_add(usage.resident);
            staging_stuck = staging_stuck.saturating_add(usage.staging_stuck);
            in_flight_stuck = in_flight_stuck.saturating_add(usage.in_flight_stuck);
            resident_stuck = resident_stuck.saturating_add(usage.resident_stuck);
        }
        let period_index = current_period_index();
        let allowance = PROCESS_ALLOWANCE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reserved_bytes_this_period = if allowance.period_index == period_index {
            allowance.reserved_bytes
        } else {
            0
        };
        let queue = PROCESS_PREPARATION
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let retained = retained_bytes(&state);
        // Registry and quarantine frames are both sampled: a generation change can move a frame
        // that still has attached consumers into quarantine, and reporting zero there would read
        // as a withdrawn consumer. The union also avoids counting one consumer twice when two
        // generation views share it.
        let (consumers, consumer_unknown_frames) = {
            let mut attached = std::collections::BTreeSet::new();
            let mut unknown = 0;
            for index in 0..state.frames.len() + state.quarantined_views.len() {
                match retained_frame_at(&state, index).paint_state.try_lock() {
                    Ok(paint) => attached.extend(paint.consumers.iter().copied()),
                    Err(_) => unknown += 1,
                }
            }
            (attached.len(), unknown)
        };
        ImageUploadCounters {
            retained_frames: state.frames.len(),
            backup_claims: state.backup_claims.values().copied().sum(),
            backup_origins: state.backup_claims.len(),
            quarantined_frames: state.quarantined_views.len(),
            pool_count: state.pools.len(),
            staging_reservation_bytes: staging,
            in_flight_reservation_bytes: in_flight,
            resident_reservation_bytes: resident,
            quarantined_staging_bytes: staging_stuck,
            quarantined_in_flight_bytes: in_flight_stuck,
            quarantined_resident_bytes: resident_stuck,
            decode_calls: state.decode_calls,
            reuse_calls: state.reuse_calls,
            packed_retained_bytes: retained.packed,
            decoded_retained_bytes: retained.decoded,
            cpu_retained_bytes: retained.cpu,
            period_index,
            reserved_bytes_this_period,
            period_capacity_bytes: PERIOD_UPLOAD_CAP_BYTES,
            paint_issued_bytes: allowance.paint_issued_bytes,
            paint_issued_tiles: allowance.paint_issued_tiles,
            repaint_calls: allowance.repaint_calls,
            evicted_frames: state.evicted_frames,
            atlas_drop_calls: state.atlas_drop_calls,
            released_payload_bytes: state.released_payload_bytes,
            quarantined_payload_bytes: state.quarantined_payload_bytes,
            quarantine_capacity_bytes: quarantine_capacity(),
            consumers,
            consumer_unknown_frames,
            preparation_queue_wait_nanos: queue.wait_nanos,
            preparation_queue_rejections: queue.rejections,
            preparation_queue_cancellations: queue.cancellations,
        }
    }
}

/// One immutable CPU owner per preparation origin; recovery carries all prior tile Arcs forward.
fn retain_cpu_frame(state: &mut ServiceState, frame: Arc<PreparedImage>) {
    if let Some(index) = state
        .quarantined_views
        .iter()
        .position(|previous| previous.origin == frame.origin)
    {
        state.quarantined_views[index] = frame;
        return;
    }
    state.quarantined_views.push(frame);
}

/// Retained CPU allocation accounting, deduplicated by allocation identity across service-owned
/// registered frames and quarantine wrappers. The inventory is bounded and this scan uses no
/// diagnostic heap allocation; each paint state is locked one at a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RetainedBytes {
    decoded: u64,
    packed: u64,
    cpu: u64,
}

fn retained_frame_at(state: &ServiceState, index: usize) -> &PreparedImage {
    if index < state.frames.len() {
        &state.frames[index]
    } else {
        &state.quarantined_views[index - state.frames.len()]
    }
}

fn retained_bytes(state: &ServiceState) -> RetainedBytes {
    let mut retained = RetainedBytes::default();
    let frame_count = state.frames.len() + state.quarantined_views.len();
    for index in 0..frame_count {
        let frame = retained_frame_at(state, index);
        if let Some(source) = frame.source.as_ref() {
            let raster = source.raster().rgba.as_ptr();
            let already_counted = (0..index).any(|previous_index| {
                retained_frame_at(state, previous_index)
                    .source
                    .as_ref()
                    .is_some_and(|previous| previous.raster().rgba.as_ptr() == raster)
            });
            if !already_counted {
                retained.decoded = retained
                    .decoded
                    .saturating_add(source.raster().rgba.len() as u64);
            }
        }

        let (cache, bytes) = {
            let paint = frame
                .paint_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cache = Arc::as_ptr(&paint.tiles);
            let cached = paint
                .tiles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let bytes = cached.iter().fold(0u64, |total, tile| {
                total.saturating_add(tile.transfer_bytes)
            });
            (cache, bytes)
        };
        let already_counted = (0..index).any(|previous_index| {
            let paint = retained_frame_at(state, previous_index)
                .paint_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::as_ptr(&paint.tiles) == cache
        });
        if !already_counted {
            retained.packed = retained.packed.saturating_add(bytes);
        }
    }
    retained.cpu = retained.decoded.saturating_add(retained.packed);
    retained
}

/// Drop pools that no retained frame owns and that hold no charged or quarantined bytes.
///
/// A logical generation advance creates a pool on first use; without this, every advance would
/// leave an empty entry behind and `counters()` would sum an ever-growing list. A pool that still
/// owns a retained frame or any charged/quarantined bytes is never removed.
fn prune_idle_pools(state: &mut ServiceState) {
    state.pools.retain(|(_, pool)| !pool_is_idle(&pool.usage()));
}

/// Whether a pool can be dropped: nothing is charged or quarantined against it.
///
/// Liveness is per pool, never per device generation. The independent comparison path creates a
/// pool per preparation under the current generation, so a generation-wide test kept every
/// already-empty pool alive for the rest of the process and grew both the pool list and the
/// serialized admission scan. A pool that owns a retained frame is never idle: admission charges
/// the frame to that pool before it is retained, and both release paths drop the frame from
/// `state.frames` first.
fn pool_is_idle(usage: &media::UploadUsage) -> bool {
    usage
        .staging
        .saturating_add(usage.in_flight)
        .saturating_add(usage.resident)
        .saturating_add(usage.staging_stuck)
        .saturating_add(usage.in_flight_stuck)
        .saturating_add(usage.resident_stuck)
        == 0
}

/// Whether admitting `incoming` more bytes would exceed the process budget.
///
/// Three axes are checked: the quarantine ledger, the summed staging reservations of every
/// generation and the summed in-flight reservations of every generation. Returns the retained
/// figure that the caller should report when the boundary is crossed.
fn budget_breach(
    staging_total: u64,
    in_flight_total: u64,
    quarantined: u64,
    capacity: u64,
    incoming: u64,
) -> Option<u64> {
    let retained = quarantined.max(staging_total).max(in_flight_total);
    let exceeds = |total: u64| total.saturating_add(incoming) > capacity;
    if exceeds(retained) || exceeds(staging_total) || exceeds(in_flight_total) {
        Some(retained)
    } else {
        None
    }
}

/// Which representation sources one preparation request may name.
///
/// The two identities are never mixed: a local generated/fixture key carries no canonical
/// revision, and a canonical artifact key is not a local file revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestSource {
    /// Local generated/fixture input; the key must carry local provenance.
    LocalOnly,
    /// Canonical media artifact admitted by `crates/media`; the key must carry the artifact
    /// revision that equals the request's `source_revision`.
    MediaArtifact,
}

/// Off-thread preparation policy for one explicit request.
///
/// Bundled so the shared preparation entry point keeps a small argument list.
#[derive(Clone, Copy, Debug)]
struct PreparationPolicy {
    /// Lowest viewer mip to keep; `Some(2)` is the bounded preview-only mode.
    minimum_mip: Option<u8>,
    /// Prepare a distinct entry even when an identical identity is retained.
    independent: bool,
    /// Which representation sources this request's key may name.
    identity: RequestSource,
}

fn validate_request(
    request: &UploadRequest,
    source: RequestSource,
) -> Result<(), ImageUploadError> {
    if request.device_generation != request.current_device_generation {
        return Err(ImageUploadError::StaleDeviceGeneration {
            requested: request.device_generation,
            current: request.current_device_generation,
        });
    }
    match (&request.key.source, source) {
        (RepresentationSource::Local { revision, .. }, RequestSource::LocalOnly) => {
            if *revision != request.source_revision {
                return Err(ImageUploadError::SourceRevisionMismatch {
                    key_revision: *revision,
                    requested: request.source_revision,
                });
            }
        }
        (RepresentationSource::Artifact { revision, .. }, RequestSource::MediaArtifact) => {
            // A canonical revision larger than the request's u64 identity is unverifiable here.
            let Some(revision) = revision
                .to_u128()
                .and_then(|value| u64::try_from(value).ok())
            else {
                return Err(ImageUploadError::UnverifiableSourceRevision);
            };
            if revision != request.source_revision {
                return Err(ImageUploadError::SourceRevisionMismatch {
                    key_revision: revision,
                    requested: request.source_revision,
                });
            }
        }
        (RepresentationSource::Artifact { .. }, RequestSource::LocalOnly) => {
            return Err(ImageUploadError::UnverifiableSourceRevision);
        }
        (RepresentationSource::Local { .. }, RequestSource::MediaArtifact) => {
            return Err(ImageUploadError::NotCanonicalMediaIdentity);
        }
    }
    if request.max_encoded_bytes == 0 {
        return Err(ImageUploadError::InvalidEncodedInputLimit);
    }
    Ok(())
}
fn map_media_error(error: MediaError) -> ImageUploadError {
    match error {
        MediaError::Cancelled => ImageUploadError::Cancelled,
        error => ImageUploadError::Decode(error),
    }
}

struct PreparedTile {
    level: u8,
    span: TileSpan,
    image: Arc<RenderImage>,
    transfer_bytes: u64,
}

/// One live consumer of a prepared frame: a pane, a surface or a probe view.
///
/// Ownership is explicit so a shared frame is released only after its **last** consumer detaches;
/// a pane closing must not drop a frame another pane still displays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConsumerId(u64);

impl ConsumerId {
    /// Allocate one process-unique pane/consumer identity, independent of its window.
    pub fn allocate() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

#[derive(Default)]
struct PaintState {
    owner_window: Option<AnyWindowHandle>,
    tiles: Arc<Mutex<Vec<PreparedTile>>>,
    issued: Vec<bool>,
    complete_in_scene: bool,
    cancelled_before_upload: bool,
    /// Consumers currently presenting this frame. Eviction requires this to be empty.
    consumers: std::collections::BTreeSet<ConsumerId>,
}

/// Verified source and a bounded cache of complete tiles, tied to one revision/device identity.
pub struct PreparedImage {
    identity: UploadIdentity,
    source: Option<VerifiedRaster>,
    /// Square source edge of this frame (one of [`FRAME_EDGES`]); the tile/mip geometry derives
    /// from it, never from a process-wide constant.
    edge: u32,
    /// Stable across recovery, distinct for independently prepared entries and unrelated to GPU generation.
    origin: u64,
    has_mips: bool,
    first_mip: u8,
    admission: Mutex<Option<media::AdmittedUpload>>,
    paint_state: Mutex<PaintState>,
    decode_calls: AtomicU64,
    preparation_queue_wait_nanos: AtomicU64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TileDemand {
    level: u8,
    spans: Vec<TileSpan>,
}

impl PreparedImage {
    pub fn identity(&self) -> &UploadIdentity {
        &self.identity
    }

    /// Stable preparation origin: preserved across recovery, distinct for independent entries.
    pub fn origin(&self) -> u64 {
        self.origin
    }

    /// Lowest mip retained for this frame (2 for preview-only frames, otherwise 0).
    pub fn minimum_mip(&self) -> u8 {
        self.first_mip
    }

    /// Square source edge of this frame, i.e. the geometry every tile/mip span derives from.
    pub fn edge(&self) -> u32 {
        self.edge
    }

    /// Resolve one requested mip level to a level this frame can tile.
    ///
    /// The clamp keeps the retained preview floor; the walk down handles a requested level whose
    /// edge has no 256-byte-aligned tight rows (only the smallest admitted edge is affected).
    fn usable_level(&self, requested: u8) -> u8 {
        let mut level = requested.clamp(self.first_mip, 4);
        while level > 0 && !tile_addressable(self.edge >> level) {
            level -= 1;
        }
        level
    }

    pub(crate) fn demand(
        &self,
        image_bounds: Bounds<gpui::Pixels>,
        viewport: Bounds<gpui::Pixels>,
        level: u8,
    ) -> TileDemand {
        let level = self.usable_level(level);
        TileDemand {
            level,
            spans: visible_spans(image_bounds, viewport, level, self.edge).collect(),
        }
    }

    pub fn progress(&self) -> FrameProgress {
        let state = self
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tiles = state
            .tiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        FrameProgress {
            source_revision: self.identity.source_revision,
            device_generation: self.identity.device_generation,
            issued_tiles: state.issued.iter().filter(|issued| **issued).count(),
            tile_count: tiles.len(),
            packed_tiles: tiles.len(),
            packed_bytes: tiles.iter().map(|tile| tile.transfer_bytes).sum(),
            decode_calls: self.decode_calls.load(Ordering::Relaxed),
            preparation_queue_wait_nanos: self.preparation_queue_wait_nanos.load(Ordering::Relaxed),
            complete_in_scene: state.complete_in_scene,
            cancelled_before_upload: state.cancelled_before_upload,
        }
    }

    /// Add this image to the current GPUI paint scene. New whole-image calls are admitted through
    /// the process-wide allowance. Until every tile has a successful `paint_image` return, an
    /// opaque background quad covers any early tile primitives; then all tiles are drawn together.
    pub fn paint(
        &self,
        bounds: Bounds<gpui::Pixels>,
        current_source_revision: u64,
        current_device_generation: u64,
        cancel: &Cancellation,
        window: &mut Window,
    ) -> gpui::Result<PaintStatus> {
        self.paint_view(
            ViewPaint {
                image_bounds: bounds,
                viewport: bounds,
                mip_level: 0,
                source_revision: current_source_revision,
                device_generation: current_device_generation,
                cancel,
            },
            window,
        )
    }

    /// Only intersecting complete tiles are requested, with zero overscan and no pending queue.
    /// A new viewport replaces old demand before any process-wide upload reservation is taken.
    pub fn paint_view(
        &self,
        view: ViewPaint<'_>,
        window: &mut Window,
    ) -> gpui::Result<PaintStatus> {
        let ViewPaint {
            image_bounds,
            viewport,
            mip_level,
            source_revision,
            device_generation,
            cancel,
        } = view;
        window.paint_quad(fill(viewport, rgb(0x141820)));
        let paint_period = current_period_index();
        let mut state = self
            .paint_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.complete_in_scene = false;
        let gpui::GpuDeviceState::Ready {
            generation: native_generation,
        } = window.gpu_device_state()
        else {
            return Ok(PaintStatus::DeviceUnavailable);
        };
        if device_generation != native_generation {
            return Ok(PaintStatus::StaleDeviceGeneration {
                requested: device_generation,
                current: native_generation,
            });
        }
        if cancel.is_cancelled() || state.cancelled_before_upload {
            return Ok(PaintStatus::Cancelled);
        }
        if self.identity.source_revision != source_revision {
            return Ok(PaintStatus::StaleRevision {
                requested: self.identity.source_revision,
                current: source_revision,
            });
        }
        if self.identity.device_generation != device_generation {
            return Ok(PaintStatus::StaleDeviceGeneration {
                requested: self.identity.device_generation,
                current: device_generation,
            });
        }
        if image_bounds.size.width <= gpui::Pixels::ZERO
            || image_bounds.size.height <= gpui::Pixels::ZERO
            || viewport.size.width <= gpui::Pixels::ZERO
            || viewport.size.height <= gpui::Pixels::ZERO
        {
            return Ok(PaintStatus::EmptyBounds);
        }
        let window_id = window.window_handle();
        if state.owner_window.is_some_and(|owner| owner != window_id) {
            return Ok(PaintStatus::DifferentWindow);
        }
        let mut admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(admission) = admission.as_mut() else {
            return Ok(PaintStatus::Evicted);
        };
        let level = if self.has_mips {
            self.usable_level(mip_level)
        } else {
            0
        };
        let mut visible = 0;
        let mut missing = 0;
        let mut owner = state.owner_window;
        let PaintState { tiles, issued, .. } = &mut *state;
        let tiles = tiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result =
            window.with_content_mask(Some(gpui::ContentMask { bounds: viewport }), |window| {
                for span in visible_spans(image_bounds, viewport, level, self.edge) {
                    visible += 1;
                    let Some((index, tile)) = tiles
                        .iter()
                        .enumerate()
                        .find(|(_, tile)| tile.level == level && tile.span == span)
                    else {
                        missing += 1;
                        continue;
                    };
                    let bounds = tile_bounds(image_bounds, span, level, self.edge);
                    if !issued[index] {
                        if cancel.is_cancelled() {
                            return Ok(PaintStatus::Cancelled);
                        }
                        if !period_still_current(paint_period)
                            || !reserve_process_period(
                                paint_period,
                                tile.transfer_bytes,
                                self.has_mips
                                    .then_some(self as *const PreparedImage as usize),
                            )
                        {
                            window.request_animation_frame();
                            return Ok(PaintStatus::AdmissionUnavailable);
                        }
                        if admission.stage() == UploadStage::Staged
                            && admission.begin_upload().is_err()
                        {
                            return Ok(PaintStatus::AdmissionUnavailable);
                        }
                        window.paint_image(
                            bounds,
                            bounds,
                            Corners::default(),
                            Arc::clone(&tile.image),
                            0,
                            false,
                        )?;
                        owner = Some(window_id);
                        issued[index] = true;
                        note_process_paint_issued(tile.transfer_bytes);
                    } else {
                        // Atlas cache hit under the caller-owned device-generation invariant.
                        window.paint_image(
                            bounds,
                            bounds,
                            Corners::default(),
                            Arc::clone(&tile.image),
                            0,
                            false,
                        )?;
                        note_process_repaint(1);
                    }
                }
                if missing > 0 {
                    return Ok(PaintStatus::Pending {
                        issued_tiles: visible - missing,
                        tile_count: visible,
                    });
                }
                Ok(PaintStatus::CompleteInScene {
                    tile_count: visible,
                })
            });
        drop(tiles);
        state.owner_window = owner;
        state.complete_in_scene = matches!(result, Ok(PaintStatus::CompleteInScene { .. }));
        if !state.complete_in_scene {
            window.paint_quad(fill(viewport, rgb(0x141820)));
        }
        result
    }
}

/// Geometry is DIP; the transform owner performs the physical-pixel conversion.
pub struct ViewPaint<'a> {
    pub image_bounds: Bounds<gpui::Pixels>,
    pub viewport: Bounds<gpui::Pixels>,
    pub mip_level: u8,
    pub source_revision: u64,
    pub device_generation: u64,
    pub cancel: &'a Cancellation,
}

/// Whether one tight RGBA8 image of `edge` pixels has the aligned row pitch this path requires.
///
/// A tight row is `edge * 4` bytes and must be a multiple of [`ROW_PITCH_ALIGNMENT`], i.e. the
/// edge must be a multiple of 64. Every level of an admitted 1024/2048 frame satisfies this; the
/// smallest admitted frame (320) only satisfies it at level 0, so the preview floor is derived
/// per frame instead of assuming every frame has the 2048 pyramid.
fn tile_addressable(edge: u32) -> bool {
    edge > 0 && u64::from(edge) * 4 % ROW_PITCH_ALIGNMENT == 0
}

/// The finest mip level not above `requested` whose edge can still be tiled.
fn finest_tile_level(frame_edge: u32, requested: u8) -> u8 {
    let mut level = requested.min(4);
    while level > 0 && !tile_addressable(frame_edge >> level) {
        level -= 1;
    }
    level
}

fn visible_spans(
    image: Bounds<gpui::Pixels>,
    viewport: Bounds<gpui::Pixels>,
    level: u8,
    frame_edge: u32,
) -> impl Iterator<Item = TileSpan> {
    let edge = frame_edge >> level;
    (0..edge)
        .step_by(TILE_EDGE as usize)
        .flat_map(move |y| {
            (0..edge)
                .step_by(TILE_EDGE as usize)
                .map(move |x| TileSpan {
                    x,
                    y,
                    width: TILE_EDGE.min(edge - x),
                    height: TILE_EDGE.min(edge - y),
                })
        })
        .filter(move |span| tile_bounds(image, *span, level, frame_edge).intersects(&viewport))
}

fn tile_bounds(
    bounds: Bounds<gpui::Pixels>,
    span: TileSpan,
    level: u8,
    frame_edge: u32,
) -> Bounds<gpui::Pixels> {
    let width: f32 = bounds.size.width.into();
    let height: f32 = bounds.size.height.into();
    let edge = (frame_edge >> level) as f32;
    let scale_x = width / edge;
    let scale_y = height / edge;
    let x0 = span.x as f32 * scale_x;
    let y0 = span.y as f32 * scale_y;
    let x1 = (span.x + span.width) as f32 * scale_x;
    let y1 = (span.y + span.height) as f32 * scale_y;
    Bounds::new(
        point(bounds.origin.x + px(x0), bounds.origin.y + px(y0)),
        size(px(x1 - x0), px(y1 - y0)),
    )
}

fn build_tiles(
    verified: &VerifiedRaster,
    cancel: &Cancellation,
    level: u8,
    wanted: Option<&[TileSpan]>,
) -> Result<Vec<PreparedTile>, ImageUploadError> {
    let edge = verified.size().width();
    let schedule = schedule_tiles(edge, TILE_EDGE.min(edge), PERIOD_UPLOAD_CAP_BYTES)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    if schedule.periods.len() > MAX_SCHEDULE_TILES as usize
        || !schedule.every_period_fits()
        || schedule.periods.is_empty()
    {
        return Err(ImageUploadError::InvalidRasterLayout);
    }
    let raster = verified.raster();
    let mut tiles = Vec::with_capacity(16);
    for period in &schedule.periods {
        let mut period_transfer_bytes = 0u64;
        for span in &period.tiles {
            if wanted.is_some_and(|wanted| !wanted.contains(span)) {
                continue;
            }
            if cancel.is_cancelled() {
                return Err(ImageUploadError::Cancelled);
            }
            let (row_pitch, transfer_bytes) = tile_transfer_layout(*span)?;
            if row_pitch % ROW_PITCH_ALIGNMENT != 0 {
                return Err(ImageUploadError::InvalidRasterLayout);
            }
            period_transfer_bytes = period_transfer_bytes
                .checked_add(transfer_bytes)
                .ok_or(ImageUploadError::InvalidRasterLayout)?;
            if period_transfer_bytes > PERIOD_UPLOAD_CAP_BYTES {
                return Err(ImageUploadError::InvalidRasterLayout);
            }
            let bgra = rgba_tile_to_bgra(
                &raster.rgba,
                raster.size.width(),
                raster.size.height(),
                *span,
                cancel,
            )?;
            let expected = usize::try_from(transfer_bytes)
                .map_err(|_| ImageUploadError::InvalidRasterLayout)?;
            if bgra.len() != expected || row_pitch != u64::from(span.width) * 4 {
                return Err(ImageUploadError::InvalidRasterLayout);
            }
            let buffer = RgbaImage::from_raw(span.width, span.height, bgra)
                .ok_or(ImageUploadError::InvalidRasterLayout)?;
            let image = Arc::new(RenderImage::new(vec![Frame::new(buffer)]));
            let image_bytes = image
                .as_bytes(0)
                .ok_or(ImageUploadError::InvalidRasterLayout)?;
            if image_bytes.len() != expected
                || u32::from(image.size(0).width) != span.width
                || u32::from(image.size(0).height) != span.height
            {
                return Err(ImageUploadError::InvalidRasterLayout);
            }
            tiles.push(PreparedTile {
                level,
                span: *span,
                image,
                transfer_bytes,
            });
        }
    }
    if tiles.len() != wanted.map_or(edge.div_ceil(TILE_EDGE).pow(2) as usize, <[TileSpan]>::len) {
        return Err(ImageUploadError::InvalidRasterLayout);
    }
    Ok(tiles)
}

fn tile_transfer_layout(span: TileSpan) -> Result<(u64, u64), ImageUploadError> {
    if span.width == 0 || span.height == 0 {
        return Err(ImageUploadError::InvalidRasterLayout);
    }
    let row_bytes = u64::from(span.width)
        .checked_mul(4)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let aligned_row = row_bytes
        .checked_add(ROW_PITCH_ALIGNMENT - 1)
        .map(|bytes| bytes / ROW_PITCH_ALIGNMENT * ROW_PITCH_ALIGNMENT)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let transfer_bytes = aligned_row
        .checked_mul(u64::from(span.height))
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    Ok((aligned_row, transfer_bytes))
}

fn rgba_tile_to_bgra(
    rgba: &[u8],
    frame_width: u32,
    frame_height: u32,
    span: TileSpan,
    cancel: &Cancellation,
) -> Result<Vec<u8>, ImageUploadError> {
    let right = span
        .x
        .checked_add(span.width)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let bottom = span
        .y
        .checked_add(span.height)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let source_stride = frame_width
        .checked_mul(4)
        .ok_or(ImageUploadError::InvalidRasterLayout)? as usize;
    let source_len = source_stride
        .checked_mul(frame_height as usize)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    if right > frame_width || bottom > frame_height || rgba.len() != source_len {
        return Err(ImageUploadError::InvalidRasterLayout);
    }
    let row_bytes = (span.width as usize)
        .checked_mul(4)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let output_len = row_bytes
        .checked_mul(span.height as usize)
        .ok_or(ImageUploadError::InvalidRasterLayout)?;
    let mut bgra = Vec::new();
    bgra.try_reserve_exact(output_len)
        .map_err(|_| ImageUploadError::Allocation)?;
    bgra.resize(output_len, 0);
    for y in 0..span.height {
        if cancel.is_cancelled() {
            return Err(ImageUploadError::Cancelled);
        }
        let source_row = (span.y as usize + y as usize) * source_stride + span.x as usize * 4;
        let target_row = y as usize * row_bytes;
        let source = &rgba[source_row..source_row + row_bytes];
        let target = &mut bgra[target_row..target_row + row_bytes];
        let (source_pixels, source_remainder) = source.as_chunks::<4>();
        let (target_pixels, target_remainder) = target.as_chunks_mut::<4>();
        if !source_remainder.is_empty() || !target_remainder.is_empty() {
            return Err(ImageUploadError::InvalidRasterLayout);
        }
        for (src, dst) in source_pixels.iter().zip(target_pixels.iter_mut()) {
            // Pinned GPUI RenderImage payloads are BGRA; media::DecodedRaster is RGBA.
            *dst = [src[2], src[1], src[0], src[3]];
        }
    }
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that use the process-wide preparation guard.
    static PREPARATION_SERIAL: Mutex<()> = Mutex::new(());
    #[test]
    fn a_tile_with_padded_rows_is_refused_by_the_smallest_period_cap() {
        let span = TileSpan {
            x: 0,
            y: 0,
            width: 724,
            height: 724,
        };
        let (row_pitch, transfer_bytes) = tile_transfer_layout(span).expect("aligned layout");
        assert_eq!(row_pitch, 3072);
        assert_eq!(transfer_bytes, 2_224_128);
        assert!(transfer_bytes > PERIOD_UPLOAD_CAP_BYTES);
    }

    #[test]
    fn admitted_tile_pitch_and_transfer_bytes_fit_with_alignment() {
        let span = TileSpan {
            x: 0,
            y: 0,
            width: TILE_EDGE,
            height: TILE_EDGE,
        };
        let (row_pitch, transfer_bytes) = tile_transfer_layout(span).expect("tile layout");
        assert_eq!(row_pitch, 2048);
        assert_eq!(row_pitch % ROW_PITCH_ALIGNMENT, 0);
        assert_eq!(transfer_bytes, 1024 * 1024);
        assert_eq!(transfer_bytes * 2, PERIOD_UPLOAD_CAP_BYTES);
        assert!(transfer_bytes * 3 > PERIOD_UPLOAD_CAP_BYTES);
    }

    #[test]
    fn actual_tiles_pack_in_process_periods_at_the_smallest_cap() {
        let schedule = schedule_tiles(FRAME_EDGE, TILE_EDGE, PERIOD_UPLOAD_CAP_BYTES)
            .expect("the aligned whole-image tiling exists");
        assert_eq!(schedule.period_count(), 8);
        assert!(schedule.every_period_fits());
        for period in &schedule.periods {
            let actual = period
                .tiles
                .iter()
                .map(|span| tile_transfer_layout(*span).expect("aligned span").1)
                .sum::<u64>();
            assert_eq!(actual, period.bytes);
            assert!(actual <= PERIOD_UPLOAD_CAP_BYTES);
        }
    }

    #[test]
    fn rgba_conversion_swaps_red_and_blue_and_preserves_alpha() {
        let rgba = [255, 0, 0, 17, 0, 0, 255, 231];
        let tile = TileSpan {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        };
        let bgra = rgba_tile_to_bgra(&rgba, 2, 1, tile, &Cancellation::default())
            .expect("the source rectangle is valid");
        assert_eq!(bgra, [0, 0, 255, 17, 255, 0, 0, 231]);
    }

    #[test]
    fn cancelled_tile_conversion_does_not_publish_partial_bytes() {
        let cancel = Cancellation::default();
        cancel.cancel();
        let rgba = [0; 8];
        let tile = TileSpan {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        };
        assert_eq!(
            rgba_tile_to_bgra(&rgba, 2, 1, tile, &cancel),
            Err(ImageUploadError::Cancelled)
        );
    }

    #[test]
    fn period_allowance_is_shared_and_never_exceeds_the_process_cap() {
        let mut process = PeriodAllowance::default();
        assert!(process.reserve(7, 1024 * 1024, None));
        // A second pane in the same period spends the same process allowance.
        assert!(process.reserve(7, 1024 * 1024, None));
        assert!(!process.reserve(7, 1, None));
        assert_eq!(process.reserved_bytes, PERIOD_UPLOAD_CAP_BYTES);
        assert!(process.reserve(8, 1024 * 1024, None));
        assert_eq!(process.reserved_bytes, 1024 * 1024);
        assert!(process.reserve(9, 1024 * 1024, Some(11)));
        assert!(!process.reserve(9, 1024 * 1024, Some(11)));
        assert!(process.reserve(9, 1024 * 1024, Some(12)));
        assert_eq!(process.reserved_bytes, PERIOD_UPLOAD_CAP_BYTES);
    }

    #[test]
    fn request_identity_rejects_stale_generation_and_revision_before_decode() {
        let key = RepresentationKey {
            source: RepresentationSource::Local {
                provenance: media::LocalProvenance::Fixture {
                    fixture: media::LocalId::new("img3-test").expect("fixture id"),
                    manifest: media::LocalId::new("img3-manifest").expect("manifest id"),
                    source: media::LocalId::new("img3-source").expect("source id"),
                },
                revision: 4,
            },
            kind: desktop_protocol::RepresentationKind::Preview,
            size: media::PixelSize::new(FRAME_EDGE, FRAME_EDGE).expect("frame size"),
            orientation: media::Orientation::Normal,
            policy: media::DecodePolicy {
                decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                colour: media::LocalId::new("identity-rgb").expect("colour id"),
                generation: 1,
            },
        };
        let request = UploadRequest {
            key,
            source_revision: 3,
            device_generation: 1,
            current_device_generation: 2,
            decode_limits: media::DecodeBudget::ratified_default()
                .limits()
                .expect("declared decode limits"),
            max_encoded_bytes: 16 * 1024 * 1024,
        };
        assert!(matches!(
            validate_request(&request, RequestSource::LocalOnly),
            Err(ImageUploadError::StaleDeviceGeneration {
                requested: 1,
                current: 2
            })
        ));
        let mut current = request;
        current.current_device_generation = 1;
        assert!(matches!(
            validate_request(&current, RequestSource::LocalOnly),
            Err(ImageUploadError::SourceRevisionMismatch {
                key_revision: 4,
                requested: 3
            })
        ));
    }

    #[test]
    fn the_media_path_requires_canonical_artifact_identity_and_its_canonical_revision() {
        fn canonical_key(revision: desktop_protocol::Counter) -> RepresentationKey {
            RepresentationKey {
                source: RepresentationSource::Artifact {
                    server: desktop_protocol::ServerId::new("server-1").expect("server id"),
                    epoch: desktop_protocol::EpochId::new("epoch-1").expect("epoch id"),
                    artifact: desktop_protocol::ArtifactId::new("artifact-a").expect("artifact id"),
                    digest: desktop_protocol::ArtifactDigest::new("sha256:artifact")
                        .expect("artifact digest"),
                    revision,
                },
                kind: desktop_protocol::RepresentationKind::Original,
                size: media::PixelSize::new(FRAME_EDGE, FRAME_EDGE).expect("frame size"),
                orientation: media::Orientation::Normal,
                policy: media::DecodePolicy {
                    decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                    colour: media::LocalId::new("identity-rgb").expect("colour id"),
                    generation: 1,
                },
            }
        }
        let local = RepresentationKey {
            source: RepresentationSource::Local {
                provenance: media::LocalProvenance::Generated {
                    generator: media::LocalId::new("gen").expect("generator id"),
                    manifest: media::LocalId::new("manifest").expect("manifest id"),
                    source: media::LocalId::new("source").expect("source id"),
                },
                revision: 1,
            },
            kind: desktop_protocol::RepresentationKind::Original,
            size: media::PixelSize::new(FRAME_EDGE, FRAME_EDGE).expect("frame size"),
            orientation: media::Orientation::Normal,
            policy: media::DecodePolicy {
                decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                colour: media::LocalId::new("identity-rgb").expect("colour id"),
                generation: 1,
            },
        };
        let mut request = UploadRequest {
            key: local,
            source_revision: 1,
            device_generation: 1,
            current_device_generation: 1,
            decode_limits: media::DecodeBudget::ratified_default()
                .limits()
                .expect("declared decode limits"),
            max_encoded_bytes: 16 * 1024 * 1024,
        };
        // The media route never accepts local provenance, and the local route never accepts a
        // canonical artifact key: the two identities cannot be substituted for each other.
        assert!(matches!(
            validate_request(&request, RequestSource::MediaArtifact),
            Err(ImageUploadError::NotCanonicalMediaIdentity)
        ));
        request.key = canonical_key(desktop_protocol::Counter::from_u128(5));
        request.source_revision = 5;
        assert!(matches!(
            validate_request(&request, RequestSource::LocalOnly),
            Err(ImageUploadError::UnverifiableSourceRevision)
        ));
        assert!(validate_request(&request, RequestSource::MediaArtifact).is_ok());
        request.source_revision = 4;
        assert!(matches!(
            validate_request(&request, RequestSource::MediaArtifact),
            Err(ImageUploadError::SourceRevisionMismatch {
                key_revision: 5,
                requested: 4
            })
        ));
        // A canonical revision beyond the u64 request identity stays unverifiable.
        request.key = canonical_key(desktop_protocol::Counter::from_u128(
            u128::from(u64::MAX) + 1,
        ));
        request.source_revision = u64::MAX;
        assert!(matches!(
            validate_request(&request, RequestSource::MediaArtifact),
            Err(ImageUploadError::UnverifiableSourceRevision)
        ));
    }

    #[test]
    fn the_process_budget_boundary_is_inclusive_and_per_axis() {
        let capacity = 4096u64;
        let incoming = 1024u64;
        // The largest total that still admits `incoming` bytes exactly at the cap.
        let exact = capacity - incoming;
        let over = exact + 1;
        for axis in 0..3 {
            let below = match axis {
                0 => (exact - 1, 0, 0),
                1 => (0, exact - 1, 0),
                _ => (0, 0, exact - 1),
            };
            let at = match axis {
                0 => (exact, 0, 0),
                1 => (0, exact, 0),
                _ => (0, 0, exact),
            };
            let beyond = match axis {
                0 => (over, 0, 0),
                1 => (0, over, 0),
                _ => (0, 0, over),
            };
            assert_eq!(
                budget_breach(below.0, below.1, below.2, capacity, incoming),
                None,
                "axis {axis}: below the boundary is allowed"
            );
            assert_eq!(
                budget_breach(at.0, at.1, at.2, capacity, incoming),
                None,
                "axis {axis}: exactly at the boundary is allowed"
            );
            assert_eq!(
                budget_breach(beyond.0, beyond.1, beyond.2, capacity, incoming),
                Some(over),
                "axis {axis}: one byte over the boundary is refused"
            );
        }
        // All three axes exactly at the cap still admit; the largest axis is what gets reported.
        assert_eq!(
            budget_breach(exact, exact, exact, capacity, incoming),
            None,
            "three axes exactly at the cap still admit"
        );
        assert_eq!(
            budget_breach(exact, over, 0, capacity, incoming),
            Some(over),
            "the reported figure is the largest axis"
        );
    }

    #[test]
    fn only_pools_with_no_charge_are_dropped() {
        let idle = media::UploadUsage {
            staging: 0,
            in_flight: 0,
            resident: 0,
            staging_stuck: 0,
            in_flight_stuck: 0,
            resident_stuck: 0,
            unreclaimed: 0,
        };
        assert!(pool_is_idle(&idle));
        // Charged or quarantined bytes keep their own pool alive. A retained frame always holds a
        // resident charge, which is what replaces the old per-generation liveness test: the
        // independent comparison path creates a pool per preparation, so two pools share one
        // generation and only the owning pool may survive.
        for usage in [
            media::UploadUsage { staging: 1, ..idle },
            media::UploadUsage {
                in_flight: 1,
                ..idle
            },
            media::UploadUsage {
                resident: 1,
                ..idle
            },
            media::UploadUsage {
                staging_stuck: 1,
                ..idle
            },
            media::UploadUsage {
                in_flight_stuck: 1,
                ..idle
            },
            media::UploadUsage {
                resident_stuck: 1,
                ..idle
            },
        ] {
            assert!(!pool_is_idle(&usage));
        }
    }

    #[test]
    fn an_empty_pool_is_dropped_even_when_its_generation_retains_a_frame() {
        // The independent comparison path creates a pool per preparation under the current
        // generation, so one generation can hold several pools. Liveness is per pool: only the
        // pool that owns the frame carries its charge, and an empty sibling must not survive on
        // the generation's account. The frame and pools are added and removed under one lock, so
        // no other test observing the shared service can see them.
        let service = ImageUploadService::global();
        let frame = demand_frame(0);
        let generation = frame.identity.device_generation;
        let budget = media::UploadBudget {
            staging_bytes: 1 << 20,
            in_flight_bytes: 1 << 20,
            resident_bytes: 1 << 20,
        };
        let mut state = service
            .inner
            .state
            .lock()
            .expect("image upload service state");
        state.frames.push(Arc::clone(&frame));
        state
            .pools
            .push((generation, media::UploadPool::new(budget)));
        state
            .pools
            .push((generation, media::UploadPool::new(budget)));
        prune_idle_pools(&mut state);
        let remaining = state
            .pools
            .iter()
            .filter(|(candidate, _)| *candidate == generation)
            .count();
        state
            .frames
            .retain(|candidate| !Arc::ptr_eq(candidate, &frame));
        state
            .pools
            .retain(|(candidate, _)| *candidate != generation);
        assert_eq!(
            remaining, 0,
            "a live generation must not keep an empty sibling pool alive"
        );
    }

    #[test]
    fn consumers_gate_release_until_the_last_detach() {
        let service = ImageUploadService::global();
        let identity = media::UploadIdentity {
            key: RepresentationKey {
                source: RepresentationSource::Local {
                    provenance: media::LocalProvenance::Fixture {
                        fixture: media::LocalId::new("img4-test").expect("fixture id"),
                        manifest: media::LocalId::new("img4-manifest").expect("manifest id"),
                        source: media::LocalId::new("img4-source").expect("source id"),
                    },
                    revision: 1,
                },
                kind: desktop_protocol::RepresentationKind::Preview,
                size: media::PixelSize::new(FRAME_EDGE, FRAME_EDGE).expect("frame size"),
                orientation: media::Orientation::Normal,
                policy: media::DecodePolicy {
                    decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                    colour: media::LocalId::new("identity-rgb").expect("colour id"),
                    generation: 1,
                },
            },
            source_revision: 1,
            device_generation: 7,
            content_digest: [0u8; 32],
        };
        let frame = Arc::new(PreparedImage {
            identity,
            decode_calls: AtomicU64::new(0),
            preparation_queue_wait_nanos: AtomicU64::new(0),
            source: None,
            edge: FRAME_EDGE,
            origin: NEXT_FRAME_ORIGIN.fetch_add(1, Ordering::Relaxed),
            has_mips: false,
            first_mip: 0,
            admission: Mutex::new(None),
            paint_state: Mutex::new(PaintState::default()),
        });
        // A frame nobody retained can never gain a consumer.
        assert!(!service.attach(&frame, ConsumerId::allocate(), None));
        service
            .inner
            .state
            .lock()
            .expect("image upload service state")
            .frames
            .push(Arc::clone(&frame));
        let first = ConsumerId::allocate();
        let second = ConsumerId::allocate();
        assert!(service.attach(&frame, first, None));
        // Re-attaching the same consumer is idempotent success, not a spurious failure.
        assert!(service.attach(&frame, first, None));
        assert!(service.attach(&frame, second, None));
        assert_eq!(service.consumers(&frame), 2);
        assert!(service.detach(&frame, first));
        // The shared frame survives one pane closing: the second consumer still holds it.
        assert_eq!(service.consumers(&frame), 1);
        assert!(service.detach(&frame, second));
        assert_eq!(service.consumers(&frame), 0);
        // Detaching twice is reported, not silently accepted.
        assert!(!service.detach(&frame, second));
        // A detached frame is still retained until an eviction runs on the owning window.
        assert!(service.counters().retained_frames >= 1);
        service
            .inner
            .state
            .lock()
            .expect("image upload service state")
            .frames
            .retain(|candidate| !Arc::ptr_eq(candidate, &frame));
    }

    #[test]
    fn admitted_class_never_exceeds_the_schedule_tile_ceiling() {
        let schedule = schedule_tiles(FRAME_EDGE, TILE_EDGE, PERIOD_UPLOAD_CAP_BYTES)
            .expect("bounded schedule");
        assert!(schedule.periods.len() <= MAX_SCHEDULE_TILES as usize);
        assert_eq!(
            schedule
                .periods
                .iter()
                .map(|period| period.tiles.len())
                .sum::<usize>(),
            16
        );
    }

    #[test]
    fn preparation_admission_queues_waiting_viewer_work() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let queue = &*PROCESS_PREPARATION;
        let first = queue
            .acquire(&Cancellation::default())
            .expect("first permit");
        let cancel = Cancellation::default();
        let waiter = std::thread::spawn(move || {
            let _permit = queue.acquire(&cancel).expect("queued permit");
            true
        });
        while queue.state.lock().expect("preparation queue").queue.len() != 1 {
            std::thread::yield_now();
        }
        drop(first);
        assert!(waiter.join().expect("waiter completes"));
    }

    #[test]
    fn a_frame_without_a_retained_source_cannot_prepare_tiles() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = ImageUploadService::global();
        let frame = demand_frame(0);
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(2048.0), px(2048.0)));
        let demand = frame.demand(image, image, 0);
        // A permanent configuration failure is distinct from the transient busy result.
        assert!(matches!(
            service.prepare_visible_now(&frame, &demand, &Cancellation::default()),
            Err(ImageUploadError::InvalidRasterLayout)
        ));
    }

    #[test]
    fn allocated_consumers_are_unique_per_pane() {
        let first = ConsumerId::allocate();
        let second = ConsumerId::allocate();
        assert_ne!(first, second);
        assert_ne!(second, ConsumerId::allocate());
    }

    #[test]
    fn visible_demand_selects_only_intersecting_complete_tiles() {
        let frame = demand_frame(0);
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(2048.0), px(2048.0)));
        let corner = Bounds::new(point(px(0.0), px(0.0)), size(px(500.0), px(500.0)));
        let demand = frame.demand(image, corner, 0);
        assert_eq!(demand.level, 0);
        assert_eq!(demand.spans.len(), 1);
        assert_eq!((demand.spans[0].x, demand.spans[0].y), (0, 0));
        // The whole image at a downscaled level is one complete tile, not the 16 detail tiles.
        let preview = frame.demand(image, image, 2);
        assert_eq!((preview.level, preview.spans.len()), (2, 1));
        assert_eq!(
            (preview.spans[0].width, preview.spans[0].height),
            (512, 512)
        );
        // A preview-only frame never prepares detail below its first retained level.
        assert_eq!(demand_frame(2).demand(image, image, 0).level, 2);
    }

    #[test]
    fn same_identity_shared_and_independent_entries_have_distinct_resource_accounting() {
        use image::ImageEncoder;
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");

        let identity_source = demand_frame(0);
        let request = UploadRequest {
            key: identity_source.identity.key.clone(),
            source_revision: identity_source.identity.source_revision,
            device_generation: identity_source.identity.device_generation,
            current_device_generation: identity_source.identity.device_generation,
            decode_limits: media::DecodeBudget::ratified_default()
                .limits()
                .expect("declared decode limits"),
            max_encoded_bytes: 16 * 1024 * 1024,
        };
        let rgb = vec![0; FRAME_EDGE as usize * FRAME_EDGE as usize * 3];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&rgb, FRAME_EDGE, FRAME_EDGE, image::ExtendedColorType::Rgb8)
            .expect("encode admitted RGB8 fixture");
        let verified = decode_for_upload(&encoded, request.decode_limits, &Cancellation::default())
            .expect("verify admitted fixture");
        let identity = UploadIdentity {
            key: request.key,
            source_revision: request.source_revision,
            device_generation: request.device_generation,
            content_digest: verified.content_digest(),
        };
        let service = ImageUploadService {
            inner: Arc::new(ServiceInner {
                state: Mutex::new(ServiceState::default()),
                window_frames: Mutex::new(std::collections::HashMap::new()),
                device_generation: AtomicU64::new(0),
            }),
        };
        let cancellation = Cancellation::default();
        let shared = service
            .prepare_verified(
                verified.clone(),
                identity.clone(),
                &cancellation,
                Some(0),
                false,
                None,
            )
            .expect("first shared entry");
        let shared_again = service
            .prepare_verified(
                verified.clone(),
                identity.clone(),
                &cancellation,
                Some(0),
                false,
                None,
            )
            .expect("same verified identity reuses retained entry");
        assert!(Arc::ptr_eq(&shared, &shared_again));
        let independent = service
            .prepare_verified(verified, identity, &cancellation, Some(0), true, None)
            .expect("independent same-identity entry");
        assert!(!Arc::ptr_eq(&shared, &independent));
        assert_eq!(shared.identity(), independent.identity());
        let counters = service.counters();
        assert_eq!(counters.retained_frames, 2);
        assert_eq!(counters.reuse_calls, 1);
        assert_eq!(
            counters.resident_reservation_bytes,
            2 * MAX_FRAME_RGBA8_BYTES
        );
        assert_eq!(counters.cpu_retained_bytes, MAX_FRAME_RGBA8_BYTES);
        assert_eq!(counters.decoded_retained_bytes, MAX_FRAME_RGBA8_BYTES);
        assert_eq!(counters.backup_claims, 0);
        assert_eq!(counters.backup_origins, 0);
        assert_eq!(counters.quarantined_frames, 0);
        assert_eq!(counters.pool_count, 2);

        // Exercise real admission transitions without asserting unobservable GPU completion.
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(2048.0), px(2048.0)));
        service
            .prepare_visible_now(&shared, &shared.demand(image, image, 2), &cancellation)
            .expect("prepare one visible mip");
        for frame in [&shared, &independent] {
            frame
                .admission
                .lock()
                .expect("admission")
                .as_mut()
                .expect("admitted")
                .begin_upload()
                .expect("begin transfer");
        }
        let consumer = ConsumerId::allocate();
        assert!(service.attach(&shared, consumer, None));
        service.invalidate_device_generation(2);
        assert!(!service.attach(&shared, ConsumerId::allocate(), None));
        assert!(service.detach(&shared, consumer));
        let invalidated = service.counters();
        assert_eq!(invalidated.retained_frames, 0);
        assert_eq!(invalidated.quarantined_frames, 2);
        assert_eq!(
            invalidated.quarantined_payload_bytes,
            2 * MAX_FRAME_RGBA8_BYTES
        );

        let recovered = service
            .recover_frame(&shared, 2, &cancellation)
            .expect("recover shared source");
        let recovered_again = service
            .recover_frame(&shared, 2, &cancellation)
            .expect("reuse recovered source");
        let independent_recovered = service
            .recover_frame(&independent, 2, &cancellation)
            .expect("recover independent source");
        assert!(Arc::ptr_eq(&recovered, &recovered_again));
        assert!(!Arc::ptr_eq(&recovered, &independent_recovered));
        assert_eq!(recovered.identity.device_generation, 2);
        assert_eq!(recovered.identity.key, shared.identity.key);
        assert!(std::ptr::eq(
            recovered
                .source
                .as_ref()
                .expect("recovered source")
                .raster(),
            shared.source.as_ref().expect("original source").raster(),
        ));
        let old_tiles = shared.paint_state.lock().expect("old tiles");
        let new_tiles = recovered.paint_state.lock().expect("new tiles");
        assert!(Arc::ptr_eq(&old_tiles.tiles, &new_tiles.tiles));
        assert_eq!(new_tiles.issued, vec![false]);
        drop(new_tiles);
        drop(old_tiles);
        let usage = service.counters();
        assert_eq!(
            usage.cpu_retained_bytes,
            MAX_FRAME_RGBA8_BYTES + 1024 * 1024
        );
        assert_eq!(usage.packed_retained_bytes, 1024 * 1024);
        assert_eq!(usage.decoded_retained_bytes, MAX_FRAME_RGBA8_BYTES);
        assert_eq!(usage.quarantined_frames, 2);
        assert_eq!(usage.quarantined_payload_bytes, 2 * MAX_FRAME_RGBA8_BYTES);
        assert_eq!(
            usage.staging_reservation_bytes + usage.quarantined_staging_bytes,
            4 * MAX_FRAME_RGBA8_BYTES
        );
        assert!(matches!(
            service.recover_frame(&shared, 1, &cancellation),
            Err(ImageUploadError::StaleDeviceGeneration {
                requested: 1,
                current: 2
            })
        ));
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            service.recover_frame(&shared, 2, &cancelled),
            Err(ImageUploadError::Cancelled)
        ));
        service.invalidate_device_generation(3);
        service.invalidate_device_generation(2);
        assert!(matches!(
            service.recover_frame(&shared, 2, &cancellation),
            Err(ImageUploadError::StaleDeviceGeneration {
                requested: 2,
                current: 3
            })
        ));
        assert_eq!(
            service.counters().cpu_retained_bytes,
            usage.cpu_retained_bytes
        );
        assert_eq!(
            service.counters().quarantined_payload_bytes,
            usage.quarantined_payload_bytes
        );
        for generation in 3..12 {
            let current = service
                .recover_frame(&shared, generation, &cancellation)
                .expect("recover through the retained CPU cache");
            service.invalidate_device_generation(generation + 1);
            assert_eq!(current.identity.device_generation, generation);
            assert_eq!(
                service.counters().cpu_retained_bytes,
                usage.cpu_retained_bytes
            );
            assert_eq!(
                service.counters().quarantined_payload_bytes,
                usage.quarantined_payload_bytes
            );
            assert_eq!(
                service
                    .inner
                    .state
                    .lock()
                    .expect("cache state")
                    .quarantined_views
                    .len(),
                2
            );
        }
    }

    fn recovery_service() -> ImageUploadService {
        ImageUploadService {
            inner: Arc::new(ServiceInner {
                state: Mutex::new(ServiceState::default()),
                window_frames: Mutex::new(std::collections::HashMap::new()),
                device_generation: AtomicU64::new(0),
            }),
        }
    }

    /// Prepare one real admitted frame for the given device generation.
    fn prepared_for_recovery(
        service: &ImageUploadService,
        generation: u64,
        independent: bool,
    ) -> Arc<PreparedImage> {
        use image::ImageEncoder;
        let key = demand_frame(0).identity.key.clone();
        let request = UploadRequest {
            key,
            source_revision: 1,
            device_generation: generation,
            current_device_generation: generation,
            decode_limits: media::DecodeBudget::ratified_default()
                .limits()
                .expect("declared decode limits"),
            max_encoded_bytes: 16 * 1024 * 1024,
        };
        let rgb = vec![0; FRAME_EDGE as usize * FRAME_EDGE as usize * 3];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&rgb, FRAME_EDGE, FRAME_EDGE, image::ExtendedColorType::Rgb8)
            .expect("encode admitted RGB8 fixture");
        let verified = decode_for_upload(&encoded, request.decode_limits, &Cancellation::default())
            .expect("verify admitted fixture");
        let content_digest = verified.content_digest();
        service
            .prepare_verified(
                verified,
                UploadIdentity {
                    key: request.key,
                    source_revision: request.source_revision,
                    device_generation: generation,
                    content_digest,
                },
                &Cancellation::default(),
                Some(0),
                independent,
                None,
            )
            .expect("prepared frame")
    }

    #[test]
    fn recovery_rebinds_the_same_cpu_payload_and_shared_tile_cache() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 4, false);
        let before = service.counters();
        let tiles = Arc::clone(&frame.paint_state.lock().expect("frame").tiles);

        service.invalidate_device_generation(5);
        assert_eq!(service.counters().retained_frames, 0);

        let recovered = service
            .recover_frame(&frame, 5, &Cancellation::default())
            .expect("retained CPU payload rebinds to the current generation");
        assert_eq!(recovered.identity.device_generation, 5);
        assert!(
            std::ptr::eq(
                recovered.source.as_ref().expect("source").raster(),
                frame.source.as_ref().expect("source").raster(),
            ),
            "recovery must reuse the exact verified CPU pixels"
        );
        assert!(
            Arc::ptr_eq(&recovered.paint_state.lock().expect("frame").tiles, &tiles),
            "recovery must share the prepared tile cache instead of rebuilding it"
        );
        assert!(
            recovered
                .paint_state
                .lock()
                .expect("frame")
                .issued
                .iter()
                .all(|issued| !*issued),
            "a new generation re-issues every tile"
        );
        let after = service.counters();
        assert_eq!(after.cpu_retained_bytes, before.cpu_retained_bytes);
        assert_eq!(after.packed_retained_bytes, before.packed_retained_bytes);
        assert_eq!(
            service
                .inner
                .state
                .lock()
                .expect("cache state")
                .quarantined_views
                .len(),
            1,
            "one retained owner per preparation origin"
        );
    }

    #[test]
    fn recovery_refuses_a_generation_the_service_already_invalidated() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 3, false);
        service.invalidate_device_generation(6);
        assert!(matches!(
            service.recover_frame(&frame, 5, &Cancellation::default()),
            Err(ImageUploadError::StaleDeviceGeneration {
                requested: 5,
                current: 6
            })
        ));
    }

    #[test]
    fn repeated_unpainted_recovery_keeps_one_cpu_owner_and_stable_charges() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let mut frame = prepared_for_recovery(&service, 2, false);
        let baseline = service.counters();
        let tiles = Arc::clone(&frame.paint_state.lock().expect("frame").tiles);

        for generation in 3..=5u64 {
            service.invalidate_device_generation(generation);
            frame = service
                .recover_frame(&frame, generation, &Cancellation::default())
                .expect("bounded repeated recovery");
            let counters = service.counters();
            assert_eq!(counters.cpu_retained_bytes, baseline.cpu_retained_bytes);
            assert_eq!(
                counters.packed_retained_bytes,
                baseline.packed_retained_bytes
            );
            assert_eq!(
                counters.quarantined_payload_bytes, baseline.quarantined_payload_bytes,
                "a never-painted transfer is released, not quarantined for every generation"
            );
            assert_eq!(
                service
                    .inner
                    .state
                    .lock()
                    .expect("cache state")
                    .quarantined_views
                    .len(),
                1
            );
            assert!(Arc::ptr_eq(
                &frame.paint_state.lock().expect("frame").tiles,
                &tiles
            ));
        }
    }

    #[test]
    fn recovery_adds_a_generation_view_without_taking_a_cpu_frame_slot() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        // Two windows already own the process ceiling of two independent frames.
        let first = prepared_for_recovery(&service, 1, true);
        let second = prepared_for_recovery(&service, 1, true);
        assert_ne!(first.origin, second.origin);
        assert_eq!(service.counters().retained_frames, 2);
        let before = service.counters();

        let recovered = service
            .recover_frame(&first, 2, &Cancellation::default())
            .expect("a retained payload recovers even when every frame slot is in use");
        assert_eq!(recovered.identity.device_generation, 2);
        assert_eq!(recovered.origin, first.origin);
        assert_eq!(service.counters().retained_frames, 3);
        // The third entry is a generation view over pixels already owned: no new CPU payload.
        assert_eq!(
            service.counters().cpu_retained_bytes,
            before.cpu_retained_bytes
        );
        assert_eq!(
            service.counters().packed_retained_bytes,
            before.packed_retained_bytes
        );
    }

    #[test]
    fn withdrawn_origins_release_cpu_ownership_and_free_the_ceiling() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        // Two different images were prepared and their GPU transfer never completed.
        let first = prepared_for_recovery(&service, 1, true);
        let second = prepared_for_recovery(&service, 1, true);
        // A candidate still referenced by a consumer keeps its owner.
        let consumer = ConsumerId::allocate();
        assert!(service.attach(&first, consumer, None));
        service.invalidate_device_generation(2);
        assert_eq!(
            service
                .inner
                .state
                .lock()
                .expect("cache state")
                .quarantined_views
                .len(),
            2
        );
        assert!(!service.release_origin(first.origin()));
        assert!(service.detach(&first, consumer));
        // Both candidates left the display; their CPU owners are reclaimed.
        assert!(service.release_origin(first.origin()));
        assert!(service.release_origin(second.origin()));
        assert_eq!(service.counters().cpu_retained_bytes, 0);
        assert_eq!(service.counters().packed_retained_bytes, 0);
        // The reclaimed ceiling admits an unrelated image at the current generation.
        let third = prepared_for_recovery(&service, 2, true);
        assert_eq!(third.identity.device_generation, 2);
        assert_eq!(service.counters().retained_frames, 1);
    }

    #[test]
    fn release_waits_for_registry_removal_and_then_reclaims_the_origin() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, false);
        service.invalidate_device_generation(2);
        let recovered = service
            .recover_frame(&frame, 2, &Cancellation::default())
            .expect("rebind");
        let origin = recovered.origin();
        let before = service.counters();

        // Ordering contract: while the rebound frame is still registered, a close-before-paint
        // must not pretend the owner was reclaimed.
        assert!(
            !service.release_origin(origin),
            "registry entry still holds the origin"
        );
        assert_eq!(
            service.counters().cpu_retained_bytes,
            before.cpu_retained_bytes
        );
        // The unpainted frame is discarded from the registry, then the release succeeds.
        assert!(service.discard_unpainted(&recovered));
        assert!(service.release_origin(origin));
        assert_eq!(service.counters().cpu_retained_bytes, 0);
        assert_eq!(service.counters().packed_retained_bytes, 0);
    }

    #[test]
    fn a_quarantined_consumer_is_still_observed_and_clears_on_withdrawal() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, false);
        let consumer = ConsumerId::allocate();
        assert!(service.attach(&frame, consumer, None));
        // A generation change moves a frame that may still be presented into quarantine. Counting
        // only the registry would report zero consumers and read as a withdrawn consumer.
        service.invalidate_device_generation(2);
        assert_eq!(service.counters().retained_frames, 0);
        assert_eq!(service.counters().quarantined_frames, 1);
        assert_eq!(service.counters().consumers, 1);
        assert_eq!(service.counters().consumer_unknown_frames, 0);

        // The last withdrawal is the point where consumers actually reach zero.
        assert!(service.detach(&frame, consumer));
        assert_eq!(service.counters().consumers, 0);
        assert_eq!(service.counters().consumer_unknown_frames, 0);
    }

    #[test]
    fn one_consumer_holding_two_views_is_counted_once() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, true);
        let consumer = ConsumerId::allocate();
        assert!(service.attach(&frame, consumer, None));
        service.invalidate_device_generation(2);
        let recovered = service
            .recover_frame(&frame, 2, &Cancellation::default())
            .expect("rebind");
        // Both views belong to the same pane; the counter reports one attached consumer.
        assert!(service.attach(&recovered, consumer, None));
        assert_eq!(service.counters().consumers, 1);
        assert!(service.detach(&recovered, consumer));
        assert!(service.detach(&frame, consumer));
        assert_eq!(service.counters().consumers, 0);
    }

    #[test]
    fn completed_transfer_releases_only_after_the_last_backup() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, false);
        let mut admission = frame
            .admission
            .lock()
            .expect("admission")
            .take()
            .expect("resident");
        admission.begin_upload().expect("begin transfer");
        let bytes = admission.bytes();
        let pool = admission.owning_pool();
        drop(admission);
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = ready.clone();
        {
            let mut state = service.inner.state.lock().expect("service");
            state.frames.clear();
            state.quarantined_payload_bytes = bytes;
            retain_cpu_frame(&mut state, frame.clone());
            state.pending_transfers.push(PendingTransfer {
                complete: Box::new(move || signal.load(Ordering::Acquire)),
                pool: pool.clone(),
                frame: frame.clone(),
                bytes,
            });
        }
        service.note_composed_frame(1);
        assert_eq!(pool.usage().in_flight_stuck, bytes);
        service.claim_backup(frame.origin);
        ready.store(true, Ordering::Release);
        service.note_composed_frame(1);
        assert_eq!(pool.usage().in_flight_stuck, bytes);
        service.release_backup_claim(frame.origin);
        service.note_composed_frame(1);
        service.note_composed_frame(1);
        assert!(!pool.has_quarantine());
        let state = service.inner.state.lock().expect("service");
        assert_eq!(state.released_payload_bytes, bytes);
        assert_eq!(state.quarantined_payload_bytes, 0);
        assert!(state.quarantined_views.is_empty());
        assert!(state.pending_transfers.is_empty());
    }

    #[test]
    fn a_painted_origin_stays_charged_after_its_pane_leaves() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, false);
        let consumer = ConsumerId::allocate();
        assert!(service.attach(&frame, consumer, None));
        // Simulate an issued tile: a transfer was attempted, so its completion is unprovable.
        frame.paint_state.lock().expect("frame").issued = vec![true];
        assert!(service.detach(&frame, consumer));
        service.invalidate_device_generation(2);
        // The issued tile makes the frame unpaintable-but-owned: it moves to quarantine and the
        // release path refuses it, so the unproven transfer stays accounted for.
        assert!(
            !service.release_origin(frame.origin()),
            "a painted origin is never released as if it were unused"
        );
        assert_eq!(
            service
                .inner
                .state
                .lock()
                .expect("cache state")
                .quarantined_views
                .len(),
            1,
            "the painted frame stays retained for its unproven transfer"
        );
    }

    #[test]
    fn loading_another_candidate_reclaims_the_previous_backup() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let a = prepared_for_recovery(&service, 1, true);
        service.invalidate_device_generation(2);
        let charge = service.counters().quarantined_payload_bytes;

        // The viewer abandons A's backup when it loads another candidate: the origin leaves every
        // reference and is reclaimed, while the unproven transfer stays charged.
        assert!(service.release_origin(a.origin()));
        assert_eq!(service.counters().cpu_retained_bytes, 0);
        let b = prepared_for_recovery(&service, 2, true);
        assert_eq!(service.counters().retained_frames, 1);
        assert_eq!(service.counters().quarantined_payload_bytes, charge);
        assert_ne!(b.origin(), a.origin());
    }

    #[test]
    fn a_shared_backup_stays_counted_until_the_last_viewer_withdraws() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_for_recovery(&service, 1, true);
        assert_eq!(service.counters().pool_count, 1);
        let first = ConsumerId::allocate();
        let second = ConsumerId::allocate();
        assert!(service.attach(&frame, first, None));
        assert!(service.attach(&frame, second, None));
        // Two panes hold the same recovery backup, so the service records two claims.
        service.claim_backup(frame.origin());
        service.claim_backup(frame.origin());
        service.invalidate_device_generation(2);
        let inventory = service.counters();
        let counted = inventory.cpu_retained_bytes;
        assert!(counted > 0);
        assert_eq!(inventory.backup_claims, 2);
        assert_eq!(inventory.backup_origins, 1);
        assert_eq!(inventory.quarantined_frames, 1);
        assert_eq!(inventory.pool_count, 0);
        assert!(
            !service.release_origin(frame.origin()),
            "a claimed backup is never released by a direct request"
        );

        // One pane switches candidate: its claim leaves, the shared pixels stay counted.
        assert!(service.detach(&frame, first));
        assert!(!service.release_backup_claim(frame.origin()));
        let after_first = service.counters();
        assert_eq!(after_first.cpu_retained_bytes, counted);
        assert_eq!(after_first.backup_claims, 1);
        assert_eq!(after_first.backup_origins, 1);
        // The last pane leaves: the owner is reclaimed.
        assert!(service.detach(&frame, second));
        assert!(service.release_backup_claim(frame.origin()));
        let released = service.counters();
        assert_eq!(released.cpu_retained_bytes, 0);
        assert_eq!(released.backup_claims, 0);
        assert_eq!(released.backup_origins, 0);
        assert_eq!(released.quarantined_frames, 0);
    }

    #[test]
    fn replacing_one_of_two_shared_backups_keeps_the_other_claim() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let shared = prepared_for_recovery(&service, 1, true);
        service.invalidate_device_generation(2);
        let shared_only = service.counters().cpu_retained_bytes;
        let replacement = prepared_for_recovery(&service, 2, true);
        let both = service.counters().cpu_retained_bytes;
        let shared_origin = shared.origin();

        // Both panes held the shared image and claimed it; one pane now adopts the replacement,
        // which must withdraw exactly one claim for the shared image.
        service.claim_backup(shared_origin);
        service.claim_backup(shared_origin);
        service.claim_backup(replacement.origin());
        assert!(!service.release_backup_claim(shared_origin));
        assert_eq!(
            service.counters().cpu_retained_bytes,
            both,
            "the remaining pane still holds the shared pixels"
        );
        assert!(!service.release_origin(shared_origin));

        // The last claim leaves: exactly the shared payload is reclaimed.
        assert!(service.release_backup_claim(shared_origin));
        assert_eq!(
            service.counters().cpu_retained_bytes,
            both - shared_only,
            "only the replacement's payload stays counted"
        );
    }

    /// One canonical-looking upload request for a real admitted frame of `edge` pixels.
    fn geometry_request(edge: u32) -> UploadRequest {
        UploadRequest {
            key: RepresentationKey {
                source: RepresentationSource::Local {
                    provenance: media::LocalProvenance::Fixture {
                        fixture: media::LocalId::new("geom-fixture").expect("fixture id"),
                        manifest: media::LocalId::new("geom-manifest").expect("manifest id"),
                        source: media::LocalId::new("geom-source").expect("source id"),
                    },
                    revision: 1,
                },
                kind: desktop_protocol::RepresentationKind::Preview,
                size: media::PixelSize::new(edge, edge).expect("frame size"),
                orientation: media::Orientation::Normal,
                policy: media::DecodePolicy {
                    decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                    colour: media::LocalId::new("identity-rgb").expect("colour id"),
                    generation: 1,
                },
            },
            source_revision: 1,
            device_generation: 1,
            current_device_generation: 1,
            decode_limits: media::DecodeBudget::ratified_default()
                .limits()
                .expect("declared decode limits"),
            max_encoded_bytes: 16 * 1024 * 1024,
        }
    }

    /// Encode and admit one real frame of an admitted edge for the given request.
    fn verified_fixture(request: &UploadRequest, edge: u32) -> VerifiedRaster {
        use image::ImageEncoder;
        let rgb = vec![0; edge as usize * edge as usize * 3];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&rgb, edge, edge, image::ExtendedColorType::Rgb8)
            .expect("encode admitted RGB8 fixture");
        decode_for_upload(&encoded, request.decode_limits, &Cancellation::default())
            .expect("verify admitted fixture")
    }

    /// Encode, admit and prepare one real frame of an admitted edge.
    fn prepared_frame_of_edge(
        service: &ImageUploadService,
        edge: u32,
        minimum_mip: Option<u8>,
    ) -> Arc<PreparedImage> {
        let request = geometry_request(edge);
        let verified = verified_fixture(&request, edge);
        let identity = UploadIdentity {
            key: request.key,
            source_revision: request.source_revision,
            device_generation: request.device_generation,
            content_digest: verified.content_digest(),
        };
        service
            .prepare_verified(
                verified,
                identity,
                &Cancellation::default(),
                minimum_mip,
                false,
                None,
            )
            .expect("prepared frame")
    }

    #[test]
    fn tile_addressable_edges_follow_the_aligned_row_requirement() {
        for edge in [2048, 1024, 512, 320, 256, 128, 64] {
            assert!(tile_addressable(edge), "{edge} rows are 256-byte aligned");
        }
        for edge in [0, 20, 40, 63, 80, 160, 319, 321, 1023, 2047] {
            assert!(!tile_addressable(edge), "{edge} rows are not aligned");
        }
        assert_eq!(finest_tile_level(2048, 2), 2);
        assert_eq!(finest_tile_level(1024, 4), 4);
        assert_eq!(finest_tile_level(320, 4), 0);
        assert_eq!(finest_tile_level(320, 2), 0);
    }

    #[test]
    fn each_admitted_edge_prepares_a_frame_with_its_own_geometry() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        // 1024 keeps the ordinary preview floor: level 2 is 256 px with aligned rows.
        let frame = prepared_frame_of_edge(&service, 1024, Some(2));
        assert_eq!(frame.edge(), 1024);
        assert_eq!(frame.minimum_mip(), 2);
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(1024.0), px(1024.0)));
        let demand = frame.demand(image, image, 2);
        assert_eq!(demand.level, 2);
        assert_eq!(
            demand.spans,
            [TileSpan {
                x: 0,
                y: 0,
                width: 256,
                height: 256
            }]
        );
        // The 320 artifact has no aligned edge below level 0, so its preview floor is level 0 and
        // a whole-image (phase 0 / fit) demand falls back to the only tiled level it owns.
        let frame = prepared_frame_of_edge(&service, 320, Some(2));
        assert_eq!(frame.edge(), 320);
        assert_eq!(frame.minimum_mip(), 0);
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(320.0), px(320.0)));
        let demand = frame.demand(image, image, 4);
        assert_eq!(demand.level, 0);
        assert_eq!(
            demand.spans,
            [TileSpan {
                x: 0,
                y: 0,
                width: 320,
                height: 320
            }]
        );
        // A smaller admitted frame is charged its real bytes, not the 2048 ceiling.
        assert_eq!(
            service.counters().cpu_retained_bytes,
            rgba8_frame_bytes(1024) + rgba8_frame_bytes(320)
        );
    }

    #[test]
    fn the_smallest_admitted_frame_builds_its_single_tile() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        let frame = prepared_frame_of_edge(&service, 320, Some(2));
        let image = Bounds::new(point(px(0.0), px(0.0)), size(px(320.0), px(320.0)));
        let demand = frame.demand(image, image, 4);
        assert_eq!(demand.level, 0);
        service
            .prepare_visible_now(&frame, &demand, &Cancellation::default())
            .expect("the single 320x320 tile is built");
        let progress = frame.progress();
        assert_eq!(progress.tile_count, 1);
        assert_eq!(
            progress.packed_bytes,
            u64::from(320_u32) * u64::from(320_u32) * 4
        );
    }

    #[test]
    fn a_mip_derivative_of_a_larger_source_cannot_be_prepared_as_a_frame() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        // A 512 px level of a 1024 source keeps the 1024 class proof but is not the source raster;
        // presenting it as its own frame would mislabel the geometry.
        let request = geometry_request(1024);
        let rgb = vec![0; 1024 * 1024 * 3];
        let mut encoded = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut encoded)
                .write_image(&rgb, 1024, 1024, image::ExtendedColorType::Rgb8)
                .expect("encode admitted fixture");
        }
        let verified = decode_for_upload(&encoded, request.decode_limits, &Cancellation::default())
            .expect("verify admitted fixture");
        let derivative = verified
            .mip(1, &Cancellation::default())
            .expect("level one");
        assert_eq!(derivative.size().width(), 512);
        let identity = UploadIdentity {
            key: RepresentationKey {
                size: media::PixelSize::new(512, 512).expect("derivative size"),
                ..request.key
            },
            source_revision: 1,
            device_generation: 1,
            content_digest: derivative.content_digest(),
        };
        assert!(matches!(
            service.prepare_verified(
                derivative,
                identity,
                &Cancellation::default(),
                Some(0),
                false,
                None,
            ),
            Err(ImageUploadError::InvalidRasterLayout)
        ));
    }

    #[test]
    fn a_canonical_artifact_identity_prepares_through_the_same_upload_boundary() {
        let _serial = PREPARATION_SERIAL.lock().expect("test serialization");
        let service = recovery_service();
        // The media presentation route names the canonical artifact, not a local file. Its
        // revision must agree with the request, and the pixels still have to match the identity.
        let mut request = geometry_request(1024);
        request.key.source = RepresentationSource::Artifact {
            server: desktop_protocol::ServerId::new("server-1").expect("server id"),
            epoch: desktop_protocol::EpochId::new("epoch-1").expect("epoch id"),
            artifact: desktop_protocol::ArtifactId::new("artifact-a").expect("artifact id"),
            digest: desktop_protocol::ArtifactDigest::new("sha256:artifact")
                .expect("artifact digest"),
            revision: desktop_protocol::Counter::from_u128(1),
        };
        let verified = verified_fixture(&request, 1024);
        let identity = UploadIdentity {
            key: request.key.clone(),
            source_revision: request.source_revision,
            device_generation: request.device_generation,
            content_digest: verified.content_digest(),
        };
        let frame = service
            .prepare_verified(
                verified,
                identity,
                &Cancellation::default(),
                Some(2),
                false,
                None,
            )
            .expect("a canonical artifact frame is prepared");
        assert_eq!(frame.edge(), 1024);
        assert_eq!(frame.identity().key, request.key);
    }

    fn demand_frame(first_mip: u8) -> Arc<PreparedImage> {
        Arc::new(PreparedImage {
            identity: media::UploadIdentity {
                key: RepresentationKey {
                    source: RepresentationSource::Local {
                        provenance: media::LocalProvenance::Fixture {
                            fixture: media::LocalId::new("img5-demand").expect("fixture id"),
                            manifest: media::LocalId::new("img5-manifest").expect("manifest id"),
                            source: media::LocalId::new("img5-source").expect("source id"),
                        },
                        revision: 1,
                    },
                    kind: desktop_protocol::RepresentationKind::Preview,
                    size: media::PixelSize::new(FRAME_EDGE, FRAME_EDGE).expect("frame size"),
                    orientation: media::Orientation::Normal,
                    policy: media::DecodePolicy {
                        decoder: media::LocalId::new("png-rgb8").expect("decoder id"),
                        colour: media::LocalId::new("identity-rgb").expect("colour id"),
                        generation: 1,
                    },
                },
                source_revision: 1,
                device_generation: 1,
                content_digest: [0u8; 32],
            },
            source: None,
            edge: FRAME_EDGE,
            origin: NEXT_FRAME_ORIGIN.fetch_add(1, Ordering::Relaxed),
            decode_calls: AtomicU64::new(0),
            preparation_queue_wait_nanos: AtomicU64::new(0),
            has_mips: true,
            first_mip,
            admission: Mutex::new(None),
            paint_state: Mutex::new(PaintState::default()),
        })
    }
}
