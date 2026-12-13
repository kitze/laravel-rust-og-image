use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::cache;
use laravel::context::Context;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{ImageHrefResolver, ImageKind, Options, Tree, fontdb, roxmltree};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::card::{OgCard, render_card_svg, validate_dimensions};
use crate::config::OgImageConfig;
use crate::error::OgImageError;

const RENDER_CACHE_VERSION: &str = "v3";
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_PNG_BASE64_BYTES: usize = 32 * 1024 * 1024;
const MAX_SVG_ELEMENTS: usize = 10_000;
const MAX_SVG_DEPTH: usize = 64;
const MAX_EMBEDDED_IMAGE_PIXELS: u64 = 4096 * 4096;

struct CompletedRender {
    image: RenderedOgImage,
    cached_record: Option<String>,
    cache_written: AtomicBool,
}

type SingleFlightResult = Result<Arc<CompletedRender>, OgImageError>;
type SingleFlightMap = Mutex<HashMap<String, watch::Receiver<Option<SingleFlightResult>>>>;

/// Computes IEEE 802.3 CRC-32 used by PNG chunk framing.
fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Computes a strong quoted SHA-256 `ETag` (`"<32-hex>"`) from encoded PNG bytes.
#[must_use]
pub fn compute_png_etag(png: &[u8]) -> String {
    let digest = Sha256::digest(png);
    format!("\"{}\"", hex::encode(&digest[..16]))
}

/// Validates that a byte slice is a structurally complete PNG (`PNG_MAGIC`, valid `IHDR` with
/// expected dimensions, valid IEEE CRC-32 checksum on every chunk, at least one `IDAT` chunk,
/// and terminating `IEND` chunk at EOF).
fn is_valid_png_with_dimensions(png: &[u8], expected_width: u32, expected_height: u32) -> bool {
    // Minimum valid PNG: 8-byte magic + 25-byte IHDR + 12-byte IDAT + 12-byte IEND.
    if png.len() < 57 || &png[..8] != PNG_MAGIC {
        return false;
    }

    let ihdr_len = u32::from_be_bytes([png[8], png[9], png[10], png[11]]);
    if ihdr_len != 13 || &png[12..16] != b"IHDR" {
        return false;
    }
    let ihdr_expected_crc = u32::from_be_bytes([png[29], png[30], png[31], png[32]]);
    if png_crc32(&png[12..29]) != ihdr_expected_crc {
        return false;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if width != expected_width || height != expected_height {
        return false;
    }

    let mut pos = 8 + 12 + 13; // right after IHDR chunk (len + type + 13B data + 4B CRC)
    let mut saw_idat = false;
    while pos + 12 <= png.len() {
        let chunk_len =
            u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let chunk_type = &png[pos + 4..pos + 8];
        if !chunk_type.iter().all(u8::is_ascii_alphabetic) {
            return false;
        }
        let Some(next_pos) = pos.checked_add(12).and_then(|p| p.checked_add(chunk_len)) else {
            return false;
        };
        if next_pos > png.len() {
            return false;
        }
        let crc_start = next_pos - 4;
        let expected_crc = u32::from_be_bytes([
            png[crc_start],
            png[crc_start + 1],
            png[crc_start + 2],
            png[crc_start + 3],
        ]);
        if png_crc32(&png[pos + 4..crc_start]) != expected_crc {
            return false;
        }

        if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            return chunk_len == 0 && saw_idat && next_pos == png.len();
        }
        pos = next_pos;
    }

    false
}

/// Result of rendering an OpenGraph card or SVG document to PNG.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderedOgImage {
    /// Raw encoded PNG bytes.
    pub png: Vec<u8>,
    /// Deterministic strong quoted ETag (`"<sha256-prefix>"`) computed from the PNG bytes.
    pub etag: String,
    /// Rendered PNG width in pixels.
    pub width: u32,
    /// Rendered PNG height in pixels.
    pub height: u32,
}

impl RenderedOgImage {
    /// Constructs a [`RenderedOgImage`] from raw PNG bytes and explicit dimensions, computing
    /// its strong HTTP `ETag` directly from the final PNG bytes.
    #[must_use]
    pub fn from_png(png: Vec<u8>, width: u32, height: u32) -> Self {
        let etag = compute_png_etag(&png);
        Self {
            png,
            etag,
            width,
            height,
        }
    }
}

impl fmt::Debug for RenderedOgImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderedOgImage")
            .field("png_bytes", &self.png.len())
            .field("etag", &self.etag)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

#[derive(Clone)]
struct FontSnapshot {
    db: Arc<fontdb::Database>,
    fingerprint: String,
}

struct FontRegistryState {
    snapshot: FontSnapshot,
    registered_digests: BTreeSet<[u8; 32]>,
}

struct InFlightGuard {
    map: Arc<SingleFlightMap>,
    key: String,
    tx: Option<watch::Sender<Option<SingleFlightResult>>>,
}

impl InFlightGuard {
    fn finish(mut self, result: SingleFlightResult) {
        self.remove_entry();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
    }

    fn remove_entry(&self) {
        let mut guard = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&self.key);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.tx.is_some() {
            // Leader was cancelled/dropped before calling `finish`: remove map entry first, then
            // drop `tx` so waiting followers observe `RecvError` and retry cleanly.
            self.remove_entry();
            let _ = self.tx.take();
        }
    }
}

enum SingleFlightSlot {
    Leader(InFlightGuard, watch::Receiver<Option<SingleFlightResult>>),
    Follower(watch::Receiver<Option<SingleFlightResult>>),
}

/// Pure-Rust OpenGraph SVG-to-PNG renderer backed by `resvg` and `tiny-skia`.
///
/// Keeps its [`usvg::fontdb::Database`] and deterministic font fingerprint together in an atomic
/// snapshot (`Arc<RwLock<FontRegistryState>>`), bounds concurrent blocking rasterizations via a
/// shared `Semaphore`, and coalesces concurrent identical card cache misses via per-key
/// single-flight deduplication.
///
/// # Security Note on Raw SVG Input
///
/// [`OgImageRenderer::render_svg_to_png`] is intended for **trusted or developer-authored SVG**.
/// While it blocks DTD/ENTITY declarations, `<script>` elements, external hrefs, excessive element
/// counts, and (by default) `data:` URI images, it is not a general browser SVG sanitizer.
/// For request-facing card endpoints whose text derives from query parameters, sign or rate-limit
/// requests so attackers cannot trigger unbounded distinct renders.
#[derive(Clone)]
pub struct OgImageRenderer {
    config: OgImageConfig,
    fonts: Arc<RwLock<FontRegistryState>>,
    render_semaphore: Arc<Semaphore>,
    in_flight: Arc<SingleFlightMap>,
    render_count: Arc<AtomicU64>,
}

impl fmt::Debug for OgImageRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let faces = self.loaded_font_faces();
        f.debug_struct("OgImageRenderer")
            .field("config", &self.config)
            .field("loaded_font_faces", &faces)
            .field("max_concurrent_renders", &self.config.clamped_max_concurrent_renders())
            .field("render_count", &self.render_count())
            .finish()
    }
}

impl OgImageRenderer {
    /// Creates a new renderer from [`OgImageConfig`], returning an error if any configured
    /// `OG_IMAGE_FONT_PATHS` entry fails to load.
    ///
    /// When `config.load_system_fonts` is `true`, system fonts are scanned once during
    /// construction and retained in a shared `Arc<fontdb::Database>`. Note that system font
    /// discovery makes output host-dependent; for reproducible renders across containers, set
    /// `OG_IMAGE_LOAD_SYSTEM_FONTS=false` and provide fixed fonts via `OG_IMAGE_FONT_PATHS` or
    /// [`Self::with_font_bytes`].
    pub fn try_new(config: OgImageConfig) -> Result<Self, OgImageError> {
        let mut db = fontdb::Database::new();
        if config.load_system_fonts {
            db.load_system_fonts();
        }

        let mut registered_digests = BTreeSet::new();
        for font_path in config.parsed_font_paths() {
            load_font_file_into_db(&mut db, &mut registered_digests, Path::new(font_path))?;
        }

        configure_default_sans_serif(&mut db, config.effective_font_family());
        let fingerprint =
            compute_font_fingerprint(&db, &registered_digests, config.effective_font_family());

        let max_concurrent = config.clamped_max_concurrent_renders();
        let state = FontRegistryState {
            snapshot: FontSnapshot {
                db: Arc::new(db),
                fingerprint,
            },
            registered_digests,
        };

        Ok(Self {
            config,
            fonts: Arc::new(RwLock::new(state)),
            render_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            render_count: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Creates a new renderer from [`OgImageConfig`].
    ///
    /// Any errors loading entries in `OG_IMAGE_FONT_PATHS` are logged as warnings; use
    /// [`Self::try_new`] to fail fast on invalid boot-time font paths.
    #[must_use]
    pub fn new(config: OgImageConfig) -> Self {
        let mut db = fontdb::Database::new();
        if config.load_system_fonts {
            db.load_system_fonts();
        }

        let mut registered_digests = BTreeSet::new();
        for font_path in config.parsed_font_paths() {
            if let Err(err) =
                load_font_file_into_db(&mut db, &mut registered_digests, Path::new(font_path))
            {
                tracing::warn!(
                    font_path = %font_path,
                    error = %err,
                    "Failed to load configured OG_IMAGE_FONT_PATHS entry"
                );
            }
        }

        configure_default_sans_serif(&mut db, config.effective_font_family());
        let fingerprint =
            compute_font_fingerprint(&db, &registered_digests, config.effective_font_family());

        let max_concurrent = config.clamped_max_concurrent_renders();
        let state = FontRegistryState {
            snapshot: FontSnapshot {
                db: Arc::new(db),
                fingerprint,
            },
            registered_digests,
        };

        Self {
            config,
            fonts: Arc::new(RwLock::new(state)),
            render_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            render_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns the active [`OgImageConfig`].
    #[must_use]
    pub fn config(&self) -> &OgImageConfig {
        &self.config
    }

    /// Returns a snapshot `Arc` handle to the loaded font database.
    #[must_use]
    pub fn fontdb(&self) -> Arc<fontdb::Database> {
        self.font_snapshot().db
    }

    /// Returns the number of font faces currently loaded.
    #[must_use]
    pub fn loaded_font_faces(&self) -> usize {
        self.font_snapshot().db.len()
    }

    /// Returns the total number of actual blocking PNG rasterizations performed by this renderer.
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.render_count.load(Ordering::Relaxed)
    }

    fn font_snapshot(&self) -> FontSnapshot {
        self.fonts
            .read()
            .map(|guard| guard.snapshot.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().snapshot.clone())
    }

    /// Registers custom TTF/OTF font bytes (e.g. from `include_bytes!`).
    ///
    /// Deduplicates by SHA-256 digest: calling this repeatedly with identical font bytes is an
    /// idempotent no-op returning `Ok(0)` without allocating additional font faces or altering
    /// cache keys. Intended for boot-time initialization rather than per-request handlers.
    pub fn register_font_bytes(&self, bytes: &[u8]) -> Result<usize, OgImageError> {
        validate_font_slice(bytes)?;
        let digest: [u8; 32] = Sha256::digest(bytes).into();

        // Fast path: check under read lock first to avoid write contention on duplicate calls.
        {
            let guard = self
                .fonts
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.registered_digests.contains(&digest) {
                return Ok(0);
            }
        }

        let mut guard = self
            .fonts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.registered_digests.contains(&digest) {
            return Ok(0);
        }

        let db = Arc::make_mut(&mut guard.snapshot.db);
        let before = db.len();
        db.load_font_data(bytes.to_vec());
        let added = db.len().saturating_sub(before);
        if added == 0 {
            return Err(OgImageError::FontLoad(
                "no valid TTF/OTF font faces were found in the supplied bytes".to_owned(),
            ));
        }

        configure_default_sans_serif(db, self.config.effective_font_family());
        guard.registered_digests.insert(digest);
        guard.snapshot.fingerprint = compute_font_fingerprint(
            &guard.snapshot.db,
            &guard.registered_digests,
            self.config.effective_font_family(),
        );

        Ok(added)
    }

    /// Loads and registers a TTF/OTF font file from disk.
    ///
    /// Intended for boot-time initialization with trusted local font paths. Returns `Ok(0)` if
    /// identical font bytes were already registered.
    pub fn register_font_file(&self, path: impl AsRef<Path>) -> Result<usize, OgImageError> {
        let bytes = read_bounded_font_file(path.as_ref())?;
        self.register_font_bytes(&bytes)
    }

    /// Builder-style helper to register embedded font bytes during initialization.
    pub fn with_font_bytes(self, bytes: &[u8]) -> Result<Self, OgImageError> {
        self.register_font_bytes(bytes)?;
        Ok(self)
    }

    /// Builder-style helper to register a font file from disk during initialization.
    pub fn with_font_file(self, path: impl AsRef<Path>) -> Result<Self, OgImageError> {
        self.register_font_file(path)?;
        Ok(self)
    }

    /// Generates the escaped, wrapped SVG document for an [`OgCard`].
    ///
    /// Enforces card field length limits, color validation, dimensions, and the renderer's
    /// configured `max_svg_bytes` budget.
    pub fn render_card_svg(&self, card: &OgCard) -> Result<String, OgImageError> {
        let (svg, _, _) = render_card_svg(
            card,
            self.config.effective_font_family(),
            self.config.clamped_width(),
            self.config.clamped_height(),
        )?;
        let max_bytes = self.config.effective_max_svg_bytes();
        if svg.len() > max_bytes {
            return Err(OgImageError::SvgTooLarge {
                actual: svg.len(),
                max: max_bytes,
            });
        }
        Ok(svg)
    }

    /// Looks up the cached strong HTTP `ETag` for an [`OgCard`] without fetching or decoding
    /// cached PNG bytes or triggering a render.
    ///
    /// Returns `Ok(Some(etag))` when the card's rendered PNG ETag is present in `laravel::cache`,
    /// or `Ok(None)` on a cache miss (or when caching is disabled / outside a Laravel context).
    /// Pair with [`crate::if_none_match_matches`] and [`crate::not_modified_response`] to answer
    /// conditional `304 Not Modified` requests without rasterization or base64 decoding.
    pub async fn etag_for(&self, card: &OgCard) -> Result<Option<String>, OgImageError> {
        let (svg, width, height) = render_card_svg(
            card,
            self.config.effective_font_family(),
            self.config.clamped_width(),
            self.config.clamped_height(),
        )?;
        let max_bytes = self.config.effective_max_svg_bytes();
        if svg.len() > max_bytes {
            return Err(OgImageError::SvgTooLarge {
                actual: svg.len(),
                max: max_bytes,
            });
        }

        let snapshot = self.font_snapshot();
        if snapshot.db.is_empty() {
            return Err(OgImageError::NoFontsLoaded);
        }

        if self.config.cache_ttl_secs == 0 || Context::current().is_none() {
            return Ok(None);
        }

        let hash_hex = self.compute_render_hash(&snapshot, &svg, width, height);
        let etag_key = format!("og_image:etag:{hash_hex}");
        match cache::get::<String>(&etag_key).await {
            Ok(Some(etag)) if is_quoted_etag(&etag) => Ok(Some(etag)),
            Ok(_) => Ok(None),
            Err(err) => {
                tracing::warn!(
                    cache_key = %etag_key,
                    error = %err,
                    "Failed to read cached OG ETag"
                );
                Ok(None)
            }
        }
    }

    /// Rasterizes an SVG string to PNG bytes on a bounded blocking Tokio worker thread.
    ///
    /// Acquires a render concurrency permit (moving the owned permit inside `spawn_blocking` so
    /// request cancellation cannot leak concurrency slots), validates XML security and element
    /// budgets on the blocking worker, and rasterizes with `resvg` + `tiny-skia`.
    pub async fn render_svg_to_png(
        &self,
        svg: &str,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, OgImageError> {
        let snapshot = self.font_snapshot();
        self.render_svg_to_png_with_snapshot(svg, width, height, snapshot)
            .await
    }

    async fn render_completed_with_snapshot(
        &self,
        svg: String,
        width: u32,
        height: u32,
        snapshot: FontSnapshot,
        encode_cache_record: bool,
    ) -> Result<Arc<CompletedRender>, OgImageError> {
        validate_dimensions(width, height)?;
        let max_bytes = self.config.effective_max_svg_bytes();
        if svg.len() > max_bytes {
            return Err(OgImageError::SvgTooLarge {
                actual: svg.len(),
                max: max_bytes,
            });
        }

        let permit = self.acquire_render_permit().await?;

        let fontdb = snapshot.db;
        let default_family = primary_font_family(self.config.effective_font_family()).to_owned();
        let allow_data_uri = self.config.allow_data_uri_images;
        let max_data_uri_bytes = self.config.effective_max_data_uri_bytes();
        let render_count = Arc::clone(&self.render_count);

        tokio::task::spawn_blocking(move || {
            let _permit: OwnedSemaphorePermit = permit;
            let png = rasterize_svg_blocking(
                &svg,
                width,
                height,
                fontdb,
                default_family,
                allow_data_uri,
                max_data_uri_bytes,
            )?;
            render_count.fetch_add(1, Ordering::Relaxed);
            let digest_hex = hex::encode(Sha256::digest(&png));
            let etag = format!("\"{}\"", &digest_hex[..32]);
            let cached_record = encode_cache_record
                .then(|| format!("{RENDER_CACHE_VERSION}:{digest_hex}:{}", STANDARD.encode(&png)));
            Ok(Arc::new(CompletedRender {
                image: RenderedOgImage {
                    png,
                    etag,
                    width,
                    height,
                },
                cached_record,
                cache_written: AtomicBool::new(false),
            }))
        })
        .await
        .map_err(|err| OgImageError::Render(format!("render worker task failed: {err}")))?
    }

    async fn render_svg_to_png_with_snapshot(
        &self,
        svg: &str,
        width: u32,
        height: u32,
        snapshot: FontSnapshot,
    ) -> Result<Vec<u8>, OgImageError> {
        let completed = self
            .render_completed_with_snapshot(svg.to_owned(), width, height, snapshot, false)
            .await?;
        Ok(Arc::try_unwrap(completed)
            .map(|c| c.image.png)
            .unwrap_or_else(|c| c.image.png.clone()))
    }

    async fn acquire_render_permit(&self) -> Result<OwnedSemaphorePermit, OgImageError> {
        let wait_ms = self.config.render_queue_timeout_ms;
        if wait_ms == 0 {
            return Arc::clone(&self.render_semaphore)
                .try_acquire_owned()
                .map_err(|_| OgImageError::Busy);
        }

        tokio::time::timeout(
            Duration::from_millis(wait_ms),
            Arc::clone(&self.render_semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| OgImageError::Busy)?
        .map_err(|_| OgImageError::Busy)
    }

    /// Renders an [`OgCard`] to PNG with a strong SHA-256 ETag (computed from the final PNG
    /// bytes), per-key single-flight deduplication, render admission control, and optional
    /// `laravel::cache` backing.
    ///
    /// Returns [`OgImageError::NoFontsLoaded`] when the font database contains zero faces rather
    /// than silently returning or caching a text-less card.
    pub async fn render_card_png(&self, card: &OgCard) -> Result<RenderedOgImage, OgImageError> {
        let (svg, width, height) = render_card_svg(
            card,
            self.config.effective_font_family(),
            self.config.clamped_width(),
            self.config.clamped_height(),
        )?;

        let max_bytes = self.config.effective_max_svg_bytes();
        if svg.len() > max_bytes {
            return Err(OgImageError::SvgTooLarge {
                actual: svg.len(),
                max: max_bytes,
            });
        }

        // Capture one immutable font snapshot so lookup and rendering always agree.
        let snapshot = self.font_snapshot();
        if snapshot.db.is_empty() {
            return Err(OgImageError::NoFontsLoaded);
        }

        let hash_hex = self.compute_render_hash(&snapshot, &svg, width, height);
        let cache_key = format!("og_image:png:{hash_hex}");
        let etag_key = format!("og_image:etag:{hash_hex}");
        let use_cache = self.config.cache_ttl_secs > 0 && Context::current().is_some();

        loop {
            if use_cache
                && let Some(hit) = self.try_read_cache(&cache_key, width, height).await
            {
                return Ok(hit);
            }

            let mut rx = match self.enter_single_flight(&cache_key) {
                SingleFlightSlot::Follower(rx) => rx,
                SingleFlightSlot::Leader(guard, rx) => {
                    // Re-check cache in case a previous leader populated it just before we entered.
                    if use_cache
                        && let Some(hit) = self.try_read_cache(&cache_key, width, height).await
                    {
                        guard.finish(Ok(Arc::new(CompletedRender {
                            image: hit.clone(),
                            cached_record: None,
                            cache_written: AtomicBool::new(true),
                        })));
                        return Ok(hit);
                    }

                    // Run rasterization in an independently owned task that holds `InFlightGuard`
                    // so cancelling the original caller preserves single-flight deduplication for
                    // waiting followers without duplicate renders or spurious Busy errors.
                    let renderer = self.clone();
                    let svg_owned = svg.clone();
                    let snap_owned = snapshot.clone();
                    let encode_cache = self.config.cache_ttl_secs > 0;
                    tokio::spawn(async move {
                        let result = renderer
                            .render_completed_with_snapshot(
                                svg_owned,
                                width,
                                height,
                                snap_owned,
                                encode_cache,
                            )
                            .await;
                        guard.finish(result);
                    });

                    rx
                }
            };

            let maybe_result = rx
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|guard| guard.clone());
            if let Some(result_cloned) = maybe_result {
                return match result_cloned {
                    Ok(completed) => {
                        if use_cache
                            && let Some(record) = completed.cached_record.as_deref()
                            && !completed.cache_written.swap(true, Ordering::AcqRel)
                        {
                            self.store_cache_record(
                                &cache_key,
                                &etag_key,
                                record,
                                &completed.image.etag,
                            )
                            .await;
                        }
                        Ok(Arc::try_unwrap(completed)
                            .map(|c| c.image)
                            .unwrap_or_else(|c| c.image.clone()))
                    }
                    Err(err) => Err(err),
                };
            }
            // Coordinator aborted before publishing; loop around to check cache or take over.
        }
    }

    fn enter_single_flight(&self, key: &str) -> SingleFlightSlot {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing_rx) = map.get(key) {
            return SingleFlightSlot::Follower(existing_rx.clone());
        }

        let (tx, rx) = watch::channel(None);
        map.insert(key.to_owned(), rx.clone());
        SingleFlightSlot::Leader(
            InFlightGuard {
                map: Arc::clone(&self.in_flight),
                key: key.to_owned(),
                tx: Some(tx),
            },
            rx,
        )
    }

    async fn try_read_cache(
        &self,
        cache_key: &str,
        width: u32,
        height: u32,
    ) -> Option<RenderedOgImage> {
        match cache::get::<String>(cache_key).await {
            Ok(Some(encoded)) => {
                if encoded.len() > MAX_CACHED_PNG_BASE64_BYTES + 128 {
                    tracing::warn!(
                        cache_key = %cache_key,
                        encoded_len = encoded.len(),
                        "Ignoring oversized cached OG PNG entry"
                    );
                    return None;
                }
                let cache_key_owned = cache_key.to_owned();
                match tokio::task::spawn_blocking(move || {
                    decode_and_verify_cache_record(&encoded, width, height)
                })
                .await
                {
                    Ok(Ok(image)) => Some(image),
                    Ok(Err(reason)) => {
                        tracing::warn!(
                            cache_key = %cache_key_owned,
                            reason = %reason,
                            "Ignoring invalid or corrupted cached OG PNG entry"
                        );
                        None
                    }
                    Err(err) => {
                        tracing::warn!(
                            cache_key = %cache_key_owned,
                            error = %err,
                            "Cached OG PNG verification worker failed; rendering fresh"
                        );
                        None
                    }
                }
            }
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    cache_key = %cache_key,
                    error = %err,
                    "Failed to read OG PNG from cache; rendering fresh"
                );
                None
            }
        }
    }

    async fn store_cache_record(
        &self,
        cache_key: &str,
        etag_key: &str,
        record: &str,
        etag: &str,
    ) {
        let ttl = Duration::from_secs(self.config.cache_ttl_secs);
        if let Err(err) = cache::put(cache_key, record.to_owned(), ttl).await {
            tracing::warn!(
                cache_key = %cache_key,
                error = %err,
                "Failed to store rendered OG PNG in cache"
            );
            return;
        }
        if let Err(err) = cache::put(etag_key, etag.to_owned(), ttl).await {
            tracing::warn!(
                cache_key = %etag_key,
                error = %err,
                "Failed to store rendered OG ETag in cache"
            );
        }
    }

    fn compute_render_hash(
        &self,
        snapshot: &FontSnapshot,
        svg: &str,
        width: u32,
        height: u32,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(RENDER_CACHE_VERSION.as_bytes());
        hasher.update(b":");
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
        hasher.update(b":");
        hasher.update(width.to_le_bytes());
        hasher.update(height.to_le_bytes());
        hasher.update([u8::from(self.config.allow_data_uri_images)]);
        hasher.update((self.config.effective_max_data_uri_bytes() as u64).to_le_bytes());
        hasher.update(b":");
        hasher.update(snapshot.fingerprint.as_bytes());
        hasher.update(b":");
        hasher.update(svg.as_bytes());
        hex::encode(hasher.finalize())
    }
}

fn decode_and_verify_cache_record(
    raw: &str,
    expected_width: u32,
    expected_height: u32,
) -> Result<RenderedOgImage, &'static str> {
    let rest = raw
        .strip_prefix(RENDER_CACHE_VERSION)
        .and_then(|s| s.strip_prefix(':'))
        .ok_or("unversioned or mismatched cache record version")?;
    let (expected_digest, b64) = rest
        .split_once(':')
        .ok_or("malformed cache record envelope")?;
    if expected_digest.len() != 64
        || !expected_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("invalid digest format in cache record");
    }
    if b64.len() > MAX_CACHED_PNG_BASE64_BYTES {
        return Err("oversized base64 payload in cache record");
    }
    let png = STANDARD
        .decode(b64.as_bytes())
        .map_err(|_| "corrupted base64 payload in cache record")?;
    let actual_digest = hex::encode(Sha256::digest(&png));
    if actual_digest != expected_digest {
        return Err("SHA-256 digest mismatch in cached PNG payload");
    }
    if !is_valid_png_with_dimensions(&png, expected_width, expected_height) {
        return Err("invalid PNG structure, CRC, or mismatched dimensions");
    }
    let etag = format!("\"{}\"", &actual_digest[..32]);
    Ok(RenderedOgImage {
        png,
        etag,
        width: expected_width,
        height: expected_height,
    })
}

fn is_quoted_etag(etag: &str) -> bool {
    let trimmed = etag.trim();
    trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"')
}

fn validate_font_slice(bytes: &[u8]) -> Result<(), OgImageError> {
    if bytes.is_empty() {
        return Err(OgImageError::FontLoad(
            "font byte slice must not be empty".to_owned(),
        ));
    }
    if bytes.len() > MAX_FONT_BYTES {
        return Err(OgImageError::FontLoad(format!(
            "font payload exceeds maximum size of {MAX_FONT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn read_bounded_font_file(path: &Path) -> Result<Vec<u8>, OgImageError> {
    let file = std::fs::File::open(path).map_err(|err| {
        tracing::error!(font_path = %path.display(), error = %err, "Failed to open font file");
        OgImageError::FontLoad("could not read configured font file".to_owned())
    })?;
    let meta = file.metadata().map_err(|err| {
        tracing::error!(font_path = %path.display(), error = %err, "Failed to stat font file");
        OgImageError::FontLoad("could not read configured font file".to_owned())
    })?;
    if !meta.is_file() {
        tracing::error!(
            font_path = %path.display(),
            "Configured font path is not a regular file"
        );
        return Err(OgImageError::FontLoad(
            "configured font path must be a regular file".to_owned(),
        ));
    }
    if meta.len() > MAX_FONT_BYTES as u64 {
        tracing::error!(
            font_path = %path.display(),
            bytes = meta.len(),
            "Configured font file exceeds maximum allowed byte size"
        );
        return Err(OgImageError::FontLoad(format!(
            "font file exceeds maximum size of {MAX_FONT_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_FONT_BYTES));
    file.take((MAX_FONT_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            tracing::error!(font_path = %path.display(), error = %err, "Failed to read font file");
            OgImageError::FontLoad("could not read configured font file".to_owned())
        })?;
    if bytes.len() > MAX_FONT_BYTES {
        tracing::error!(
            font_path = %path.display(),
            bytes = bytes.len(),
            "Configured font file exceeded maximum allowed byte size while reading"
        );
        return Err(OgImageError::FontLoad(format!(
            "font file exceeds maximum size of {MAX_FONT_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

fn load_font_file_into_db(
    db: &mut fontdb::Database,
    registered_digests: &mut BTreeSet<[u8; 32]>,
    path: &Path,
) -> Result<usize, OgImageError> {
    let bytes = read_bounded_font_file(path)?;
    validate_font_slice(&bytes)?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if registered_digests.contains(&digest) {
        return Ok(0);
    }
    let before = db.len();
    db.load_font_data(bytes);
    let added = db.len().saturating_sub(before);
    if added == 0 {
        tracing::error!(
            font_path = %path.display(),
            "Configured font file contained no valid TTF/OTF font faces"
        );
        return Err(OgImageError::FontLoad(
            "no valid TTF/OTF font faces were found in the configured font file".to_owned(),
        ));
    }
    registered_digests.insert(digest);
    Ok(added)
}

fn hash_resolved_face(hasher: &mut Sha256, db: &fontdb::Database, label: &str, family: fontdb::Family<'_>) {
    hasher.update(label.as_bytes());
    hasher.update(b"=");
    let query = fontdb::Query {
        families: &[family],
        ..fontdb::Query::default()
    };
    if let Some(face_id) = db.query(&query)
        && let Some(face) = db.face(face_id)
    {
        let primary = face.families.first().map_or("", |(n, _)| n.as_str());
        hasher.update(face.post_script_name.as_bytes());
        hasher.update(b"|");
        hasher.update(primary.as_bytes());
        hasher.update(b"|");
        hasher.update(face.weight.0.to_le_bytes());
        let _ = db.with_face_data(face_id, |data, index| {
            hasher.update(index.to_le_bytes());
            hasher.update(Sha256::digest(data));
        });
    } else {
        hasher.update(b"<none>");
    }
    hasher.update(b";");
}

fn compute_font_fingerprint(
    db: &fontdb::Database,
    registered_digests: &BTreeSet<[u8; 32]>,
    default_font_family: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(RENDER_CACHE_VERSION.as_bytes());
    hasher.update(b":");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b":");
    hasher.update(default_font_family.as_bytes());
    hasher.update(b":");
    hasher.update((db.len() as u64).to_le_bytes());

    // Capture effective resolved generic & primary family mappings (including font-file content
    // digests for system fonts) so registration-order fallbacks and system font updates never
    // collide in a shared cache.
    hasher.update(b":resolved:");
    hash_resolved_face(&mut hasher, db, "sans", fontdb::Family::SansSerif);
    hash_resolved_face(&mut hasher, db, "serif", fontdb::Family::Serif);
    hash_resolved_face(&mut hasher, db, "mono", fontdb::Family::Monospace);
    hash_resolved_face(
        &mut hasher,
        db,
        "primary",
        fontdb::Family::Name(primary_font_family(default_font_family)),
    );

    let mut face_descriptors: BTreeSet<String> = BTreeSet::new();
    for face in db.faces() {
        let primary_family = face
            .families
            .first()
            .map_or("", |(name, _)| name.as_str());
        face_descriptors.insert(format!(
            "{}|{}|{}|{:?}|{:?}",
            face.post_script_name, primary_family, face.weight.0, face.style, face.stretch
        ));
    }
    for desc in &face_descriptors {
        hasher.update(desc.as_bytes());
        hasher.update(b"\n");
    }

    hasher.update(b":digests:");
    for digest in registered_digests {
        hasher.update(digest);
    }

    hex::encode(hasher.finalize())
}

fn primary_font_family(list: &str) -> &str {
    list.split(',')
        .map(|part| part.trim().trim_matches('\'').trim_matches('"'))
        .find(|part| !part.is_empty() && !matches!(*part, "sans-serif" | "serif" | "monospace"))
        .unwrap_or("DejaVu Sans")
}

fn configure_default_sans_serif(db: &mut fontdb::Database, configured_list: &str) {
    let available: Vec<String> = db
        .faces()
        .filter_map(|face| face.families.first().map(|(name, _)| name.clone()))
        .collect();

    if available.is_empty() {
        return;
    }

    for candidate in configured_list.split(',') {
        let trimmed = candidate.trim().trim_matches('\'').trim_matches('"');
        if trimmed.is_empty() || matches!(trimmed, "sans-serif" | "serif" | "monospace") {
            continue;
        }
        if let Some(matched) = available
            .iter()
            .find(|name| name.eq_ignore_ascii_case(trimmed))
        {
            db.set_sans_serif_family(matched.clone());
            return;
        }
    }

    // Preserve fontdb's existing default sans-serif when it already resolves to a loaded face
    // (avoiding overwriting a good OS default with an arbitrary first-scanned symbol/emoji font).
    let sans_resolves = db
        .query(&fontdb::Query {
            families: &[fontdb::Family::SansSerif],
            ..fontdb::Query::default()
        })
        .is_some();
    if !sans_resolves && let Some(first) = available.first() {
        db.set_sans_serif_family(first.clone());
    }
}

/// Validates SVG XML against SSRF, LFI, DTD entity expansion, script tags, element floods, and
/// disallowed href references, returning the parsed `roxmltree::Document` for single-pass usvg
/// conversion.
fn parse_and_validate_svg(
    svg: &str,
    allow_data_uri_images: bool,
    max_data_uri_bytes: usize,
) -> Result<roxmltree::Document<'_>, OgImageError> {
    if svg.contains("<!ENTITY") || svg.contains("<!DOCTYPE") {
        return Err(OgImageError::ExternalResourceBlocked(
            "DOCTYPE and ENTITY declarations are not permitted in SVG input".to_owned(),
        ));
    }

    let xml_options = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..roxmltree::ParsingOptions::default()
    };
    let doc = roxmltree::Document::parse_with_options(svg, xml_options)
        .map_err(|err| OgImageError::SvgParse(err.to_string()))?;

    let mut element_count: usize = 0;
    let mut stack = vec![(doc.root(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        let next_depth = if node.is_element() {
            if depth > MAX_SVG_DEPTH {
                return Err(OgImageError::SvgParse(format!(
                    "SVG element nesting depth exceeds maximum allowed depth of {MAX_SVG_DEPTH}"
                )));
            }
            element_count += 1;
            if element_count > MAX_SVG_ELEMENTS {
                return Err(OgImageError::SvgTooManyElements {
                    actual: element_count,
                    max: MAX_SVG_ELEMENTS,
                });
            }

            let tag = node.tag_name().name();
            if tag.eq_ignore_ascii_case("script") {
                return Err(OgImageError::ExternalResourceBlocked(
                    "<script> elements are not permitted in SVG input".to_owned(),
                ));
            }

            for attr in node.attributes() {
                if attr.name() == "href" {
                    validate_href_value(
                        tag,
                        attr.value(),
                        allow_data_uri_images,
                        max_data_uri_bytes,
                    )?;
                }
            }
            depth + 1
        } else {
            depth
        };

        for child in node.children() {
            if child.is_element() {
                stack.push((child, next_depth));
            }
        }
    }

    Ok(doc)
}

fn validate_href_value(
    tag: &str,
    raw_href: &str,
    allow_data_uri_images: bool,
    max_data_uri_bytes: usize,
) -> Result<(), OgImageError> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    // Internal fragment references (e.g. `#og-glow-1` or `#icon`) are safe.
    if trimmed.starts_with('#') {
        return Ok(());
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") {
        if !allow_data_uri_images {
            return Err(OgImageError::ExternalResourceBlocked(format!(
                "data URI on <{tag}> is disabled by policy (set OG_IMAGE_ALLOW_DATA_URI_IMAGES=true to allow bounded raster data URIs)"
            )));
        }

        let allowed_prefixes = [
            "data:image/png;base64,",
            "data:image/jpeg;base64,",
            "data:image/jpg;base64,",
            "data:image/webp;base64,",
            "data:image/gif;base64,",
        ];
        if let Some(prefix) = allowed_prefixes.iter().find(|p| lower.starts_with(**p)) {
            let payload_len = trimmed.len().saturating_sub(prefix.len());
            if payload_len > max_data_uri_bytes {
                return Err(OgImageError::SvgTooLarge {
                    actual: payload_len,
                    max: max_data_uri_bytes,
                });
            }
            return Ok(());
        }
        return Err(OgImageError::ExternalResourceBlocked(format!(
            "disallowed data URI on <{tag}>; only base64 PNG/JPEG/WebP/GIF data URIs are allowed"
        )));
    }

    Err(OgImageError::ExternalResourceBlocked(format!(
        "external href on <{tag}> is forbidden"
    )))
}

fn dimensions_within_pixel_budget(w: u64, h: u64) -> bool {
    w > 0 && h > 0 && w.saturating_mul(h) <= MAX_EMBEDDED_IMAGE_PIXELS
}

fn parse_jpeg_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut pos = 2;
    while pos < data.len() {
        // Every JPEG marker begins with one or more 0xFF fill bytes.
        if data[pos] != 0xFF {
            return None;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            return None;
        }
        let marker = data[pos];
        pos += 1;

        match marker {
            // Stuffed zero is not a marker; EOI/SOS before SOF means no valid frame header.
            0x00 | 0xD9 | 0xDA => return None,
            // Standalone markers with no payload length.
            0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }

        if pos + 2 > data.len() {
            return None;
        }
        let seg_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if seg_len < 2 || pos.checked_add(seg_len).is_none_or(|end| end > data.len()) {
            return None;
        }

        // Start-Of-Frame markers (excluding 0xC4 DHT, 0xC8 JPG, 0xCC DAC).
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if seg_len < 7 {
                return None;
            }
            let h = u16::from_be_bytes([data[pos + 3], data[pos + 4]]);
            let w = u16::from_be_bytes([data[pos + 5], data[pos + 6]]);
            return Some((u64::from(w), u64::from(h)));
        }

        pos += seg_len;
    }

    None
}

fn webp_dimensions_within_budget(data: &[u8]) -> bool {
    if data.len() < 20 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return false;
    }

    let mut pos = 12;
    let mut saw_image_header = false;
    let mut chunks_seen = 0usize;

    while pos + 8 <= data.len() {
        chunks_seen += 1;
        if chunks_seen > 64 {
            return false;
        }
        let fourcc = &data[pos..pos + 4];
        let chunk_len =
            u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize;
        let payload_start = pos + 8;
        let Some(payload_end) = payload_start.checked_add(chunk_len) else {
            return false;
        };
        if payload_end > data.len() {
            return false;
        }
        let payload = &data[payload_start..payload_end];

        match fourcc {
            b"VP8 " => {
                // Lossy VP8 bitstream: 3-byte frame tag (bit 0 == 0 for keyframe),
                // 3-byte start code 0x9D 0x01 0x2A, then 14-bit LE width & height.
                if payload.len() < 10
                    || (payload[0] & 0x01) != 0
                    || payload[3..6] != [0x9D, 0x01, 0x2A]
                {
                    return false;
                }
                let w = u64::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
                let h = u64::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
                if !dimensions_within_pixel_budget(w, h) {
                    return false;
                }
                saw_image_header = true;
            }
            b"VP8L" => {
                // Lossless VP8L: signature 0x2F followed by 14-bit (width-1) and 14-bit (height-1).
                if payload.len() < 5 || payload[0] != 0x2F {
                    return false;
                }
                let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                let w = u64::from((bits & 0x3FFF) + 1);
                let h = u64::from(((bits >> 14) & 0x3FFF) + 1);
                if !dimensions_within_pixel_budget(w, h) {
                    return false;
                }
                saw_image_header = true;
            }
            b"VP8X" => {
                // Extended WebP: 4 bytes flags/reserved, then 24-bit LE (width-1) and (height-1).
                if payload.len() < 10 {
                    return false;
                }
                let w = u64::from(
                    u32::from(payload[4])
                        | (u32::from(payload[5]) << 8)
                        | (u32::from(payload[6]) << 16),
                ) + 1;
                let h = u64::from(
                    u32::from(payload[7])
                        | (u32::from(payload[8]) << 8)
                        | (u32::from(payload[9]) << 16),
                ) + 1;
                if !dimensions_within_pixel_budget(w, h) {
                    return false;
                }
                saw_image_header = true;
            }
            b"ANMF" => {
                // Animated WebP frame: 6 bytes X/Y origin, then 24-bit LE (width-1) and (height-1).
                if payload.len() < 12 {
                    return false;
                }
                let w = u64::from(
                    u32::from(payload[6])
                        | (u32::from(payload[7]) << 8)
                        | (u32::from(payload[8]) << 16),
                ) + 1;
                let h = u64::from(
                    u32::from(payload[9])
                        | (u32::from(payload[10]) << 8)
                        | (u32::from(payload[11]) << 16),
                ) + 1;
                if !dimensions_within_pixel_budget(w, h) {
                    return false;
                }
            }
            _ => {}
        }

        // RIFF chunks are padded to an even byte boundary.
        let padded = chunk_len.saturating_add(chunk_len & 1);
        let Some(next) = payload_start.checked_add(padded) else {
            return false;
        };
        if next >= data.len() {
            break;
        }
        pos = next;
    }

    saw_image_header
}

/// Checks encoded raster image headers for compressed pixel-bomb dimensions before decoding.
///
/// Fails closed on any unsupported format or malformed header.
fn raster_dimensions_within_budget(mime: &str, data: &[u8]) -> bool {
    match mime {
        "image/png" => {
            if data.len() >= 24
                && &data[..8] == PNG_MAGIC
                && u32::from_be_bytes([data[8], data[9], data[10], data[11]]) == 13
                && &data[12..16] == b"IHDR"
            {
                let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
                let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
                dimensions_within_pixel_budget(u64::from(w), u64::from(h))
            } else {
                false
            }
        }
        "image/gif" => {
            if data.len() >= 10 && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
                let w = u16::from_le_bytes([data[6], data[7]]);
                let h = u16::from_le_bytes([data[8], data[9]]);
                dimensions_within_pixel_budget(u64::from(w), u64::from(h))
            } else {
                false
            }
        }
        "image/jpg" | "image/jpeg" => parse_jpeg_dimensions(data)
            .is_some_and(|(w, h)| dimensions_within_pixel_budget(w, h)),
        "image/webp" => webp_dimensions_within_budget(data),
        _ => false,
    }
}

fn rasterize_svg_blocking(
    svg: &str,
    width: u32,
    height: u32,
    fontdb: Arc<fontdb::Database>,
    default_family: String,
    allow_data_uri_images: bool,
    max_data_uri_bytes: usize,
) -> Result<Vec<u8>, OgImageError> {
    let doc = parse_and_validate_svg(svg, allow_data_uri_images, max_data_uri_bytes)?;

    let blocked_external = Arc::new(AtomicBool::new(false));
    let blocked_for_string = Arc::clone(&blocked_external);
    let blocked_for_data = Arc::clone(&blocked_external);
    let total_data_bytes = Arc::new(AtomicUsize::new(0));

    let mut options = Options {
        resources_dir: None,
        font_family: default_family,
        fontdb,
        ..Options::default()
    };

    options.image_href_resolver = ImageHrefResolver {
        resolve_data: Box::new(move |mime: &str, data: Arc<Vec<u8>>, _opts: &Options| {
            if !allow_data_uri_images {
                blocked_for_data.store(true, Ordering::SeqCst);
                return None;
            }
            let prev = total_data_bytes.fetch_add(data.len(), Ordering::SeqCst);
            if data.len() > max_data_uri_bytes
                || prev.saturating_add(data.len()) > max_data_uri_bytes.saturating_mul(4)
                || !raster_dimensions_within_budget(mime, &data)
            {
                blocked_for_data.store(true, Ordering::SeqCst);
                return None;
            }
            match mime {
                "image/png" => Some(ImageKind::PNG(data)),
                "image/jpg" | "image/jpeg" => Some(ImageKind::JPEG(data)),
                "image/gif" => Some(ImageKind::GIF(data)),
                "image/webp" => Some(ImageKind::WEBP(data)),
                _ => {
                    blocked_for_data.store(true, Ordering::SeqCst);
                    None
                }
            }
        }),
        resolve_string: Box::new(move |_href: &str, _opts: &Options| {
            blocked_for_string.store(true, Ordering::SeqCst);
            None
        }),
    };

    let tree =
        Tree::from_xmltree(&doc, &options).map_err(|err| OgImageError::SvgParse(err.to_string()))?;

    if blocked_external.load(Ordering::SeqCst) {
        return Err(OgImageError::ExternalResourceBlocked(
            "external or disallowed embedded image resource resolution was blocked".to_owned(),
        ));
    }

    let mut pixmap = Pixmap::new(width, height).ok_or_else(|| {
        OgImageError::InvalidDimensions(format!("could not allocate {width}x{height} pixmap"))
    })?;

    let tree_size = tree.size();
    let tree_w = tree_size.width();
    let tree_h = tree_size.height();
    if !tree_w.is_finite() || !tree_h.is_finite() || tree_w <= 0.0 || tree_h <= 0.0 {
        return Err(OgImageError::SvgParse(
            "SVG document has non-positive or non-finite viewport dimensions".to_owned(),
        ));
    }
    let sx = width as f32 / tree_w;
    let sy = height as f32 / tree_h;
    if !sx.is_finite() || !sy.is_finite() {
        return Err(OgImageError::SvgParse(
            "SVG viewport dimensions produce a non-finite render scale".to_owned(),
        ));
    }

    resvg::render(&tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());

    pixmap
        .encode_png()
        .map_err(|err| OgImageError::Render(format!("PNG encoding failed: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_png_magic_and_ihdr_dimensions() {
        let png = Pixmap::new(320, 200).unwrap().encode_png().unwrap();
        assert!(is_valid_png_with_dimensions(&png, 320, 200));
        assert!(!is_valid_png_with_dimensions(&png, 1200, 630));
        // Truncated 24-byte header prefix and trailing garbage must be rejected.
        assert!(!is_valid_png_with_dimensions(&png[..24], 320, 200));
        let mut with_trailing = png.clone();
        with_trailing.push(0);
        assert!(!is_valid_png_with_dimensions(&with_trailing, 320, 200));
        assert!(!is_valid_png_with_dimensions(b"not a png at all", 320, 200));
        assert!(!is_valid_png_with_dimensions(b"\x89PNG\r\n\x1a\nshort", 320, 200));
    }

    #[test]
    fn rejects_raster_bomb_dimensions_before_decoding() {
        // Synthetic PNG header declaring 65535x65535 pixels (> 4096*4096 cap).
        let mut fake_bomb = Vec::new();
        fake_bomb.extend_from_slice(PNG_MAGIC);
        fake_bomb.extend_from_slice(&13_u32.to_be_bytes());
        fake_bomb.extend_from_slice(b"IHDR");
        fake_bomb.extend_from_slice(&65535_u32.to_be_bytes());
        fake_bomb.extend_from_slice(&65535_u32.to_be_bytes());
        assert!(!raster_dimensions_within_budget("image/png", &fake_bomb));

        // Valid small PNG header passes.
        let valid_png = Pixmap::new(16, 16).unwrap().encode_png().unwrap();
        assert!(raster_dimensions_within_budget("image/png", &valid_png));

        // Synthetic GIF header declaring 10000x10000 pixels rejected.
        let mut fake_gif = b"GIF89a".to_vec();
        fake_gif.extend_from_slice(&10000_u16.to_le_bytes());
        fake_gif.extend_from_slice(&10000_u16.to_le_bytes());
        assert!(!raster_dimensions_within_budget("image/gif", &fake_gif));

        // 26-byte lossless WebP (VP8L) declaring 16384x16384 pixels rejected.
        let webp_vp8l_bomb = b"RIFF\x12\0\0\0WEBPVP8L\x05\0\0\0\x2f\xff\xff\xff\x0f\0";
        assert!(!raster_dimensions_within_budget("image/webp", webp_vp8l_bomb));

        // Valid tiny WebP VP8L header (16x16 -> w-1=15, h-1=15) passes.
        let bits: u32 = 15 | (15 << 14);
        let mut valid_vp8l = b"RIFF\x12\0\0\0WEBPVP8L\x05\0\0\0\x2f".to_vec();
        valid_vp8l.extend_from_slice(&bits.to_le_bytes());
        valid_vp8l.push(0);
        assert!(raster_dimensions_within_budget("image/webp", &valid_vp8l));

        // Oversized WebP VP8X (10000x10000) rejected; malformed WebP fails closed.
        let mut webp_vp8x_bomb = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        let dim_minus_one: u32 = 9999;
        webp_vp8x_bomb.extend_from_slice(&dim_minus_one.to_le_bytes()[..3]);
        webp_vp8x_bomb.extend_from_slice(&dim_minus_one.to_le_bytes()[..3]);
        assert!(!raster_dimensions_within_budget("image/webp", &webp_vp8x_bomb));
        assert!(!raster_dimensions_within_budget("image/webp", b"not a webp"));

        // Oversized JPEG SOF0 (10000x10000) rejected; valid 64x64 JPEG SOF0 passes; junk fails closed.
        let mut jpeg_bomb = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpeg_bomb.extend_from_slice(&10000_u16.to_be_bytes());
        jpeg_bomb.extend_from_slice(&10000_u16.to_be_bytes());
        jpeg_bomb.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        assert!(!raster_dimensions_within_budget("image/jpeg", &jpeg_bomb));

        let mut jpeg_ok = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpeg_ok.extend_from_slice(&64_u16.to_be_bytes());
        jpeg_ok.extend_from_slice(&64_u16.to_be_bytes());
        jpeg_ok.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        assert!(raster_dimensions_within_budget("image/jpeg", &jpeg_ok));
        assert!(!raster_dimensions_within_budget("image/jpeg", b"not a jpeg"));
    }

    #[test]
    fn font_fingerprint_distinguishes_different_fonts_with_same_face_count() {
        let mut db_a = fontdb::Database::new();
        let mut db_b = fontdb::Database::new();
        let mut digests_a = BTreeSet::new();
        let mut digests_b = BTreeSet::new();

        digests_a.insert([1_u8; 32]);
        digests_b.insert([2_u8; 32]);

        let fp_a = compute_font_fingerprint(&db_a, &digests_a, "DejaVu Sans");
        let fp_b = compute_font_fingerprint(&db_b, &digests_b, "DejaVu Sans");
        assert_ne!(fp_a, fp_b);

        // Order-independent determinism: inserting digests in different order yields same fingerprint.
        digests_a.insert([2_u8; 32]);
        digests_b.insert([1_u8; 32]);
        assert_eq!(
            compute_font_fingerprint(&db_a, &digests_a, "DejaVu Sans"),
            compute_font_fingerprint(&db_b, &digests_b, "DejaVu Sans")
        );

        let _ = (&mut db_a, &mut db_b);
    }

    fn test_cache_app() -> laravel::foundation::Application {
        laravel::foundation::Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_envs([
                ("APP_NAME", "Acme"),
                ("APP_URL", "https://acme.test"),
                ("CACHE_STORE", "memory"),
            ])
            .create()
    }

    #[laravel::test(app = test_cache_app)]
    async fn ignores_poisoned_non_png_base64_cache_entry_and_rerenders() -> laravel::Result<()> {
        let cfg = OgImageConfig {
            load_system_fonts: true,
            cache_ttl_secs: 300,
            ..OgImageConfig::default()
        };
        let renderer = OgImageRenderer::new(cfg);
        if renderer.loaded_font_faces() == 0 {
            return Ok(());
        }

        let card = OgCard::new("Poisoned Cache Entry Recovery");
        let (svg, width, height) = render_card_svg(
            &card,
            renderer.config().effective_font_family(),
            renderer.config().clamped_width(),
            renderer.config().clamped_height(),
        )?;
        let snapshot = renderer.font_snapshot();
        let hash_hex = renderer.compute_render_hash(&snapshot, &svg, width, height);
        let cache_key = format!("og_image:png:{hash_hex}");

        // Store valid base64 that is NOT a valid PNG image.
        cache::put(
            &cache_key,
            STANDARD.encode(b"<html>not a png</html>"),
            Duration::from_secs(300),
        )
        .await?;

        // try_read_cache must reject the non-PNG payload.
        assert!(renderer.try_read_cache(&cache_key, width, height).await.is_none());

        // render_card_png must transparently re-render a real PNG and overwrite the cache.
        let rendered = renderer.render_card_png(&card).await?;
        assert_eq!(renderer.render_count(), 1);
        assert!(is_valid_png_with_dimensions(&rendered.png, width, height));

        // Subsequent render now hits the repaired valid cache entry.
        let hit = renderer.render_card_png(&card).await?;
        assert_eq!(renderer.render_count(), 1);
        assert_eq!(hit.png, rendered.png);

        // Truncated 24-byte PNG header prefix must also be rejected as a cache miss and re-rendered.
        cache::put(
            &cache_key,
            STANDARD.encode(&rendered.png[..24]),
            Duration::from_secs(300),
        )
        .await?;
        assert!(renderer.try_read_cache(&cache_key, width, height).await.is_none());
        let repaired = renderer.render_card_png(&card).await?;
        assert_eq!(renderer.render_count(), 2);
        assert_eq!(repaired.png, rendered.png);

        // Flipping 1 byte inside an IDAT chunk payload (without changing chunk lengths) must be
        // rejected by BOTH CRC-32 validation and the v3 SHA-256 cache envelope, forcing re-render.
        let mut flipped = rendered.png.clone();
        let idat_pos = flipped
            .windows(4)
            .position(|w| w == b"IDAT")
            .expect("IDAT chunk present");
        let payload_idx = idat_pos + 4;
        flipped[payload_idx] ^= 0xFF;
        assert!(!is_valid_png_with_dimensions(&flipped, width, height));

        // Even if someone stored a v3 envelope with a forged digest matching the corrupted bytes,
        // CRC-32 inside `is_valid_png_with_dimensions` rejects it!
        let forged_digest = hex::encode(Sha256::digest(&flipped));
        cache::put(
            &cache_key,
            format!("{RENDER_CACHE_VERSION}:{forged_digest}:{}", STANDARD.encode(&flipped)),
            Duration::from_secs(300),
        )
        .await?;
        assert!(renderer.try_read_cache(&cache_key, width, height).await.is_none());
        let regenerated = renderer.render_card_png(&card).await?;
        assert_eq!(renderer.render_count(), 3);
        assert_eq!(regenerated.png, rendered.png);

        Ok(())
    }
}
