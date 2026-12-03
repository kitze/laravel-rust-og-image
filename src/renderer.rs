use std::collections::{BTreeSet, HashMap};
use std::fmt;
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

const RENDER_CACHE_VERSION: &str = "v2";
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_PNG_BASE64_BYTES: usize = 32 * 1024 * 1024;
const MAX_SVG_ELEMENTS: usize = 10_000;
const MAX_EMBEDDED_IMAGE_PIXELS: u64 = 4096 * 4096;

type SingleFlightResult = Result<RenderedOgImage, OgImageError>;
type SingleFlightMap = Mutex<HashMap<String, watch::Receiver<Option<SingleFlightResult>>>>;

/// Computes a strong quoted SHA-256 `ETag` (`"<32-hex>"`) from encoded PNG bytes.
#[must_use]
pub fn compute_png_etag(png: &[u8]) -> String {
    let digest = Sha256::digest(png);
    format!("\"{}\"", hex::encode(&digest[..16]))
}

/// Validates that a byte slice starts with a well-formed PNG signature and `IHDR` header matching
/// the expected dimensions.
fn is_valid_png_with_dimensions(png: &[u8], expected_width: u32, expected_height: u32) -> bool {
    if png.len() < 24 || &png[..8] != PNG_MAGIC || &png[12..16] != b"IHDR" {
        return false;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    width == expected_width && height == expected_height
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
    Leader(InFlightGuard),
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

    async fn render_svg_to_png_with_snapshot(
        &self,
        svg: &str,
        width: u32,
        height: u32,
        snapshot: FontSnapshot,
    ) -> Result<Vec<u8>, OgImageError> {
        validate_dimensions(width, height)?;
        let max_bytes = self.config.effective_max_svg_bytes();
        if svg.len() > max_bytes {
            return Err(OgImageError::SvgTooLarge {
                actual: svg.len(),
                max: max_bytes,
            });
        }

        let permit = self.acquire_render_permit().await?;

        let svg_owned = svg.to_owned();
        let fontdb = snapshot.db;
        let default_family = primary_font_family(self.config.effective_font_family()).to_owned();
        let allow_data_uri = self.config.allow_data_uri_images;
        let max_data_uri_bytes = self.config.effective_max_data_uri_bytes();
        let render_count = Arc::clone(&self.render_count);

        tokio::task::spawn_blocking(move || {
            let _permit: OwnedSemaphorePermit = permit;
            let png = rasterize_svg_blocking(
                &svg_owned,
                width,
                height,
                fontdb,
                default_family,
                allow_data_uri,
                max_data_uri_bytes,
            )?;
            render_count.fetch_add(1, Ordering::Relaxed);
            Ok(png)
        })
        .await
        .map_err(|err| OgImageError::Render(format!("render worker task failed: {err}")))?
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

            match self.enter_single_flight(&cache_key) {
                SingleFlightSlot::Follower(mut rx) => {
                    if let Ok(result_guard) = rx.wait_for(Option::is_some).await
                        && let Some(result) = result_guard.as_ref()
                    {
                        return result.clone();
                    }
                    // Leader dropped before completing; loop around to check cache or take over.
                }
                SingleFlightSlot::Leader(guard) => {
                    // Re-check cache in case a previous leader populated it just before we entered.
                    if use_cache
                        && let Some(hit) = self.try_read_cache(&cache_key, width, height).await
                    {
                        guard.finish(Ok(hit.clone()));
                        return Ok(hit);
                    }

                    let render_result = self
                        .render_svg_to_png_with_snapshot(&svg, width, height, snapshot.clone())
                        .await
                        .map(|png| RenderedOgImage::from_png(png, width, height));

                    if let Ok(rendered) = &render_result
                        && use_cache
                    {
                        self.store_cache(&cache_key, &etag_key, rendered).await;
                    }

                    guard.finish(render_result.clone());
                    return render_result;
                }
            }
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
        map.insert(key.to_owned(), rx);
        SingleFlightSlot::Leader(InFlightGuard {
            map: Arc::clone(&self.in_flight),
            key: key.to_owned(),
            tx: Some(tx),
        })
    }

    async fn try_read_cache(
        &self,
        cache_key: &str,
        width: u32,
        height: u32,
    ) -> Option<RenderedOgImage> {
        match cache::get::<String>(cache_key).await {
            Ok(Some(encoded)) => {
                if encoded.len() > MAX_CACHED_PNG_BASE64_BYTES {
                    tracing::warn!(
                        cache_key = %cache_key,
                        encoded_len = encoded.len(),
                        "Ignoring oversized cached OG PNG entry"
                    );
                    return None;
                }
                match STANDARD.decode(encoded.as_bytes()) {
                    Ok(png) if is_valid_png_with_dimensions(&png, width, height) => {
                        Some(RenderedOgImage::from_png(png, width, height))
                    }
                    Ok(_) => {
                        tracing::warn!(
                            cache_key = %cache_key,
                            "Ignoring cached OG PNG entry with invalid PNG header or mismatched dimensions"
                        );
                        None
                    }
                    Err(err) => {
                        tracing::warn!(
                            cache_key = %cache_key,
                            error = %err,
                            "Ignoring corrupted cached OG PNG entry"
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

    async fn store_cache(&self, cache_key: &str, etag_key: &str, rendered: &RenderedOgImage) {
        let ttl = Duration::from_secs(self.config.cache_ttl_secs);
        let encoded = STANDARD.encode(&rendered.png);
        if let Err(err) = cache::put(cache_key, encoded, ttl).await {
            tracing::warn!(
                cache_key = %cache_key,
                error = %err,
                "Failed to store rendered OG PNG in cache"
            );
            return;
        }
        if let Err(err) = cache::put(etag_key, rendered.etag.clone(), ttl).await {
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
    let meta = std::fs::metadata(path).map_err(|err| {
        tracing::error!(font_path = %path.display(), error = %err, "Failed to stat font file");
        OgImageError::FontLoad("could not read configured font file".to_owned())
    })?;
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
    std::fs::read(path).map_err(|err| {
        tracing::error!(font_path = %path.display(), error = %err, "Failed to read font file");
        OgImageError::FontLoad("could not read configured font file".to_owned())
    })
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
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        element_count += 1;
        if element_count > MAX_SVG_ELEMENTS {
            return Err(OgImageError::SvgTooLarge {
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
                validate_href_value(tag, attr.value(), allow_data_uri_images, max_data_uri_bytes)?;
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

/// Checks encoded raster image headers for compressed pixel-bomb dimensions before decoding.
fn raster_dimensions_within_budget(mime: &str, data: &[u8]) -> bool {
    let dims: Option<(u64, u64)> = match mime {
        "image/png" => {
            if data.len() >= 24 && &data[..8] == PNG_MAGIC && &data[12..16] == b"IHDR" {
                let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
                let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
                Some((u64::from(w), u64::from(h)))
            } else {
                return false;
            }
        }
        "image/gif" => {
            if data.len() >= 10 && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
                let w = u16::from_le_bytes([data[6], data[7]]);
                let h = u16::from_le_bytes([data[8], data[9]]);
                Some((u64::from(w), u64::from(h)))
            } else {
                return false;
            }
        }
        "image/jpg" | "image/jpeg" | "image/webp" => None,
        _ => return false,
    };

    match dims {
        Some((w, h)) => w > 0 && h > 0 && w.saturating_mul(h) <= MAX_EMBEDDED_IMAGE_PIXELS,
        None => true,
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
    let sx = width as f32 / tree_size.width().max(1.0);
    let sy = height as f32 / tree_size.height().max(1.0);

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
        Ok(())
    }
}
