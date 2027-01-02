//! GIF catalog/categories, stickers, two-level preview decoding, favorite deduplication,
//! and user avatar lifecycle integration for [`CoreWorker`].

use std::collections::HashSet;
use std::sync::Arc;

use rudis_media::DecodedRgba;
use rudis_proto::{
    AddFavoriteGifRequest, FavoriteGifDto, GifCategoriesResponse, GifSearchResponse,
    ImportGifRequest, ImportStickerRequest, MessageDto, SendMessageRequest, StickerSearchResponse,
    UserDto,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::http_client::{HttpClient, HttpError};
use crate::picker_cache::is_valid_avatar_hash;
use crate::store::{AttachmentCache, dedup_favorite_gifs, find_matching_favorite_key};
use crate::ui_contract::GifPreviewState;

use super::CoreWorker;

const DEFAULT_GIF_PER_PAGE: u32 = 24;
const DEFAULT_GIF_LOCALE: &str = "ru_RU";
const MAX_CATALOG_ITEMS: usize = 400;
const MAX_CONCURRENT_GIF_PREVIEWS: usize = 10;
const MAX_CONCURRENT_AVATARS: usize = 4;

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(super) struct PickerBgEnvelope {
    session_epoch: u64,
    event: PickerBgEvent,
}

enum PickerBgEvent {
    GifCatalogLoaded {
        request_seq: u64,
        query: String,
        result: Result<GifSearchResponse, HttpError>,
    },
    GifCatalogMoreLoaded {
        request_seq: u64,
        requested_page: u32,
        result: Result<GifSearchResponse, HttpError>,
    },
    GifCategoriesLoaded {
        seq: u64,
        result: Result<GifCategoriesResponse, HttpError>,
    },
    FavoritesLoaded {
        seq: u64,
        result: Result<Vec<FavoriteGifDto>, HttpError>,
    },
    FavoriteAdded {
        gif_key: String,
        result: Result<FavoriteGifDto, HttpError>,
    },
    FavoriteRemoved {
        gif_key: String,
        result: Result<(), HttpError>,
    },
    PreviewCompactLoaded {
        key: String,
        compressed: Arc<Vec<u8>>,
        first_frame: Arc<DecodedRgba>,
        is_animated: bool,
    },
    PreviewAnimatedLoaded {
        key: String,
        decoded: Arc<DecodedRgba>,
    },
    PreviewPromotionFailed {
        key: String,
    },
    PreviewFailed {
        key: String,
        error: String,
    },
    GifSent {
        result: Result<MessageDto, HttpError>,
    },
    StickerCatalogLoaded {
        request_seq: u64,
        query: String,
        result: Result<StickerSearchResponse, HttpError>,
    },
    StickerCatalogMoreLoaded {
        request_seq: u64,
        requested_page: u32,
        result: Result<StickerSearchResponse, HttpError>,
    },
    StickerSent {
        result: Result<MessageDto, HttpError>,
    },
    AvatarLoaded {
        user_id: Uuid,
        requested_hash: String,
        actual_hash: String,
        result: Result<Arc<DecodedRgba>, String>,
    },
    AvatarUploadFinished {
        result: Result<UserDto, HttpError>,
    },
    AvatarDeleteFinished {
        result: Result<UserDto, HttpError>,
    },
}

pub(super) struct ToggleFavoriteGifParams {
    pub(super) gif_key: String,
    pub(super) title: String,
    pub(super) attachment_id: Option<Uuid>,
    pub(super) gif_url: String,
    pub(super) preview_url: String,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct SendGifParams {
    pub(super) chat_id: Uuid,
    pub(super) gif_url: Option<String>,
    pub(super) attachment_id: Option<Uuid>,
    pub(super) title: Option<String>,
    pub(super) gif_key: Option<String>,
    pub(super) reply_to_id: Option<Uuid>,
}

pub(super) struct PickerWorkerState {
    pub(super) bg_tx: mpsc::UnboundedSender<PickerBgEnvelope>,
    pub(super) bg_rx: mpsc::UnboundedReceiver<PickerBgEnvelope>,
    gif_request_seq: u64,
    gif_categories_seq: u64,
    gif_favorites_seq: u64,
    sticker_request_seq: u64,
    in_flight_favorite_keys: HashSet<String>,
    in_flight_gif_promotions: HashSet<String>,
    in_flight_avatars: HashSet<(Uuid, String)>,
    gif_preview_sem: Arc<tokio::sync::Semaphore>,
    avatar_sem: Arc<tokio::sync::Semaphore>,
}

impl PickerWorkerState {
    pub(super) fn new() -> Self {
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        Self {
            bg_tx,
            bg_rx,
            gif_request_seq: 0,
            gif_categories_seq: 0,
            gif_favorites_seq: 0,
            sticker_request_seq: 0,
            in_flight_favorite_keys: HashSet::new(),
            in_flight_gif_promotions: HashSet::new(),
            in_flight_avatars: HashSet::new(),
            gif_preview_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_GIF_PREVIEWS)),
            avatar_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_AVATARS)),
        }
    }

    pub(super) fn reset_for_session(&mut self) {
        self.gif_request_seq = self.gif_request_seq.saturating_add(1);
        self.gif_categories_seq = self.gif_categories_seq.saturating_add(1);
        self.gif_favorites_seq = self.gif_favorites_seq.saturating_add(1);
        self.sticker_request_seq = self.sticker_request_seq.saturating_add(1);
        self.in_flight_favorite_keys.clear();
        self.in_flight_gif_promotions.clear();
        self.in_flight_avatars.clear();
    }
}

impl CoreWorker {
    /// Starts a fresh GIF trending/search request (always hits network to refresh `gif_configured`).
    pub(super) fn spawn_gif_catalog(&mut self, http: HttpClient, query: String) {
        self.picker.gif_request_seq = self.picker.gif_request_seq.saturating_add(1);
        let request_seq = self.picker.gif_request_seq;
        let session_epoch = self.session_epoch;
        if self.state.gif_query != query || self.state.gif_active_query != query {
            self.state.gif_items.clear();
        }
        self.state.gif_loading = true;
        self.state.gif_loading_more = false;
        self.state.gif_has_next = false;
        self.state.gif_next_page = 0;
        self.state.gif_error = None;
        self.state.gif_query = query.clone();
        self.state.gif_active_query = query.clone();
        self.commit();

        let tx = self.picker.bg_tx.clone();
        tokio::spawn(async move {
            let result = if query.is_empty() {
                http.gif_trending(1, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            } else {
                http.gif_search(&query, 1, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::GifCatalogLoaded {
                    request_seq,
                    query,
                    result,
                },
            });
        });
    }

    /// Loads the next GIF catalog page for infinite scroll.
    pub(super) fn spawn_gif_load_more(&mut self, http: HttpClient) {
        if !self.state.gif_has_next
            || self.state.gif_loading
            || self.state.gif_loading_more
            || !self.state.gif_configured
            || self.state.gif_items.len() >= MAX_CATALOG_ITEMS
        {
            return;
        }
        let requested_page = self.state.gif_next_page;
        if requested_page == 0 {
            return;
        }
        self.state.gif_loading_more = true;
        self.commit();

        let request_seq = self.picker.gif_request_seq;
        let session_epoch = self.session_epoch;
        let query = self.state.gif_active_query.clone();
        let tx = self.picker.bg_tx.clone();
        tokio::spawn(async move {
            let result = if query.is_empty() {
                http.gif_trending(requested_page, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            } else {
                http.gif_search(
                    &query,
                    requested_page,
                    DEFAULT_GIF_PER_PAGE,
                    DEFAULT_GIF_LOCALE,
                )
                .await
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::GifCatalogMoreLoaded {
                    request_seq,
                    requested_page,
                    result,
                },
            });
        });
    }

    /// Loads GIF categories (always hits network to refresh `gif_configured`).
    pub(super) fn spawn_gif_categories(&mut self, http: HttpClient) {
        if self.state.gif_categories_loading && self.state.gif_configured {
            return;
        }
        self.picker.gif_categories_seq = self.picker.gif_categories_seq.saturating_add(1);
        let seq = self.picker.gif_categories_seq;
        self.state.gif_categories_loading = true;
        self.state.gif_categories_error = None;
        self.commit();

        let session_epoch = self.session_epoch;
        let tx = self.picker.bg_tx.clone();
        tokio::spawn(async move {
            let result = http.gif_categories(DEFAULT_GIF_LOCALE).await;
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::GifCategoriesLoaded { seq, result },
            });
        });
    }

    /// Loads user's favorite GIFs.
    pub(super) fn spawn_load_gif_favorites(&mut self, http: HttpClient) {
        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let seq = self.picker.gif_favorites_seq;
        tokio::spawn(async move {
            let result = http.gif_favorites().await;
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::FavoritesLoaded { seq, result },
            });
        });
    }

    /// Toggles a GIF in favorites, matching existing entries by `gif_key`, `attachment_id`,
    /// or normalized `gif_url` so duplicates are removed rather than re-added.
    pub(super) fn spawn_toggle_favorite_gif(
        &mut self,
        http: HttpClient,
        params: ToggleFavoriteGifParams,
    ) {
        let existing_key = find_matching_favorite_key(
            &self.state.gif_favorites,
            &params.gif_key,
            params.attachment_id,
            &params.gif_url,
        );
        let session_epoch = self.session_epoch;
        let tx = self.picker.bg_tx.clone();

        if let Some(target_key) = existing_key {
            if !self
                .picker
                .in_flight_favorite_keys
                .insert(target_key.clone())
            {
                return;
            }
            self.picker.gif_favorites_seq = self.picker.gif_favorites_seq.saturating_add(1);
            tokio::spawn(async move {
                let result = http.gif_remove_favorite(&target_key).await;
                let _ = tx.send(PickerBgEnvelope {
                    session_epoch,
                    event: PickerBgEvent::FavoriteRemoved {
                        gif_key: target_key,
                        result,
                    },
                });
            });
        } else {
            if !self
                .picker
                .in_flight_favorite_keys
                .insert(params.gif_key.clone())
            {
                return;
            }
            self.picker.gif_favorites_seq = self.picker.gif_favorites_seq.saturating_add(1);
            let gif_key = params.gif_key.clone();
            let req = AddFavoriteGifRequest {
                gif_key: params.gif_key,
                title: params.title,
                attachment_id: params.attachment_id,
                gif_url: params.gif_url,
                preview_url: params.preview_url,
                width: params.width,
                height: params.height,
            };
            tokio::spawn(async move {
                let result = http.gif_add_favorite(&req).await;
                let _ = tx.send(PickerBgEnvelope {
                    session_epoch,
                    event: PickerBgEvent::FavoriteAdded { gif_key, result },
                });
            });
        }
    }

    /// Requests a GIF or sticker preview thumbnail with two-stage decoding:
    /// fast first-frame decode into Level 1 (`ReadyStatic`), followed by full animation
    /// decode into Level 2 (`ReadyAnimated`) when `is_animated` is true.
    pub(super) fn spawn_request_gif_preview(
        &mut self,
        http: HttpClient,
        key: String,
        url: Option<String>,
        attachment_id: Option<Uuid>,
    ) {
        match self.state.gif_preview_state(&key) {
            GifPreviewState::Loading
            | GifPreviewState::ReadyStatic { .. }
            | GifPreviewState::ReadyAnimated(_) => return,
            GifPreviewState::Idle | GifPreviewState::Failed(_) => {}
        }
        if url.is_none() && attachment_id.is_none() {
            self.state
                .set_gif_preview_failed(key, "missing preview source".to_string());
            self.commit();
            return;
        }
        self.state.set_gif_preview_loading(key.clone());
        self.picker.in_flight_gif_promotions.insert(key.clone());
        self.commit();

        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let sem = Arc::clone(&self.picker.gif_preview_sem);
        let attachment_cache = self.state.attachment_cache.clone();
        let is_sticker_key = key.starts_with("sticker:");

        tokio::spawn(async move {
            let Ok(permit) = sem.acquire_owned().await else {
                return;
            };
            let fetched = if let Some(preview_url) = url {
                let res = if is_sticker_key {
                    http.sticker_proxy_bytes(&preview_url).await
                } else {
                    http.gif_proxy_bytes(&preview_url).await
                };
                res.map_err(|err| err.to_string())
            } else if let Some(att_id) = attachment_id {
                if let Some(cache) = attachment_cache.as_ref()
                    && let Ok(Some(cached)) = cache.get(att_id)
                {
                    Ok(cached)
                } else {
                    match http.download_attachment(att_id).await {
                        Ok(bytes) => {
                            if let Some(cache) = attachment_cache {
                                let _ = cache.put_background(att_id, bytes.clone()).await;
                            }
                            Ok(bytes)
                        }
                        Err(err) => Err(err.to_string()),
                    }
                }
            } else {
                Err("missing preview source".to_string())
            };
            // Release the network concurrency slot before CPU decoding so decoding
            // one preview never stalls downloading other previews.
            drop(permit);

            let bytes = match fetched {
                Ok(b) => Arc::new(b),
                Err(error) => {
                    let _ = tx.send(PickerBgEnvelope {
                        session_epoch,
                        event: PickerBgEvent::PreviewFailed { key, error },
                    });
                    return;
                }
            };

            let first_frame =
                match AttachmentCache::decode_first_frame_background(Arc::clone(&bytes)).await {
                    Ok(decoded) => decoded,
                    Err(err) => {
                        let _ = tx.send(PickerBgEnvelope {
                            session_epoch,
                            event: PickerBgEvent::PreviewFailed {
                                key,
                                error: err.to_string(),
                            },
                        });
                        return;
                    }
                };

            let is_animated = first_frame.is_animated;
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::PreviewCompactLoaded {
                    key: key.clone(),
                    compressed: Arc::clone(&bytes),
                    first_frame: Arc::new(first_frame.first_frame),
                    is_animated,
                },
            });

            if is_animated {
                let full_res = tokio::task::spawn_blocking(move || {
                    rudis_media::decode_image_premul(
                        &bytes,
                        rudis_media::MAX_IMAGE_DIM,
                        rudis_media::MAX_IMAGE_PIXELS,
                    )
                })
                .await;
                match full_res {
                    Ok(Ok(decoded)) => {
                        let _ = tx.send(PickerBgEnvelope {
                            session_epoch,
                            event: PickerBgEvent::PreviewAnimatedLoaded {
                                key,
                                decoded: Arc::new(decoded),
                            },
                        });
                    }
                    _ => {
                        let _ = tx.send(PickerBgEnvelope {
                            session_epoch,
                            event: PickerBgEvent::PreviewPromotionFailed { key },
                        });
                    }
                }
            }
        });
    }

    /// Promotes a Level 1 (`ReadyStatic`) GIF preview back to Level 2 (`ReadyAnimated`)
    /// strictly from cached compressed bytes with zero network requests and no `Loading` flash.
    pub(super) fn spawn_promote_gif_preview_animation(&mut self, key: String) {
        if self.state.gif_preview_state(&key).is_animated_ready() {
            return;
        }
        if self.picker.in_flight_gif_promotions.contains(&key) {
            return;
        }
        let Some(compressed) = self.state.gif_preview_compressed(&key) else {
            return;
        };
        self.picker.in_flight_gif_promotions.insert(key.clone());

        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let sem = Arc::clone(&self.picker.gif_preview_sem);
        tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let decoded_res = tokio::task::spawn_blocking(move || {
                rudis_media::decode_image_premul(
                    &compressed,
                    rudis_media::MAX_IMAGE_DIM,
                    rudis_media::MAX_IMAGE_PIXELS,
                )
            })
            .await;
            let event = match decoded_res {
                Ok(Ok(decoded)) => PickerBgEvent::PreviewAnimatedLoaded {
                    key,
                    decoded: Arc::new(decoded),
                },
                _ => PickerBgEvent::PreviewPromotionFailed { key },
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event,
            });
        });
    }

    /// Imports and sends a GIF message.
    pub(super) fn spawn_send_gif(&mut self, http: HttpClient, params: SendGifParams) {
        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let import_req = ImportGifRequest {
            gif_url: params.gif_url,
            attachment_id: params.attachment_id,
            title: params.title,
            gif_key: params.gif_key,
        };
        let chat_id = params.chat_id;
        let reply_to_id = params.reply_to_id;
        tokio::spawn(async move {
            let result = match http.gif_import(chat_id, &import_req).await {
                Ok(att) => {
                    let msg_req = SendMessageRequest {
                        client_msg_id: Uuid::new_v4(),
                        body: String::new(),
                        reply_to_id,
                        attachment_ids: vec![att.id],
                    };
                    http.send_message(chat_id, &msg_req).await
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::GifSent { result },
            });
        });
    }

    /// Starts a fresh sticker trending/search request (always hits network to refresh `sticker_configured`).
    pub(super) fn spawn_sticker_catalog(&mut self, http: HttpClient, query: String) {
        self.picker.sticker_request_seq = self.picker.sticker_request_seq.saturating_add(1);
        let request_seq = self.picker.sticker_request_seq;
        let session_epoch = self.session_epoch;
        self.state.sticker_loading = true;
        self.state.sticker_loading_more = false;
        self.state.sticker_has_next = false;
        self.state.sticker_next_page = 0;
        self.state.sticker_error = None;
        self.state.sticker_active_query = query.clone();
        self.commit();

        let tx = self.picker.bg_tx.clone();
        tokio::spawn(async move {
            let result = if query.is_empty() {
                http.sticker_trending(1, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            } else {
                http.sticker_search(&query, 1, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::StickerCatalogLoaded {
                    request_seq,
                    query,
                    result,
                },
            });
        });
    }

    /// Loads the next sticker catalog page for infinite scroll.
    pub(super) fn spawn_sticker_load_more(&mut self, http: HttpClient) {
        if !self.state.sticker_has_next
            || self.state.sticker_loading
            || self.state.sticker_loading_more
            || !self.state.sticker_configured
            || self.state.sticker_items.len() >= MAX_CATALOG_ITEMS
        {
            return;
        }
        let requested_page = self.state.sticker_next_page;
        if requested_page == 0 {
            return;
        }
        self.state.sticker_loading_more = true;
        self.commit();

        let request_seq = self.picker.sticker_request_seq;
        let session_epoch = self.session_epoch;
        let query = self.state.sticker_active_query.clone();
        let tx = self.picker.bg_tx.clone();
        tokio::spawn(async move {
            let result = if query.is_empty() {
                http.sticker_trending(requested_page, DEFAULT_GIF_PER_PAGE, DEFAULT_GIF_LOCALE)
                    .await
            } else {
                http.sticker_search(
                    &query,
                    requested_page,
                    DEFAULT_GIF_PER_PAGE,
                    DEFAULT_GIF_LOCALE,
                )
                .await
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::StickerCatalogMoreLoaded {
                    request_seq,
                    requested_page,
                    result,
                },
            });
        });
    }

    /// Imports and sends a sticker message.
    pub(super) fn spawn_send_sticker(
        &mut self,
        http: HttpClient,
        chat_id: Uuid,
        sticker_url: String,
        title: String,
        reply_to_id: Option<Uuid>,
    ) {
        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let trimmed_title = title.trim();
        let import_req = ImportStickerRequest {
            sticker_url,
            title: (!trimmed_title.is_empty()).then(|| trimmed_title.to_string()),
        };
        tokio::spawn(async move {
            let result = match http.sticker_import(chat_id, &import_req).await {
                Ok(att) => {
                    let msg_req = SendMessageRequest {
                        client_msg_id: Uuid::new_v4(),
                        body: String::new(),
                        reply_to_id,
                        attachment_ids: vec![att.id],
                    };
                    http.send_message(chat_id, &msg_req).await
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::StickerSent { result },
            });
        });
    }

    /// Fetches (disk cache -> HTTP) and decodes a user avatar into `AvatarImageCache`.
    pub(super) fn spawn_request_user_avatar(
        &mut self,
        http: HttpClient,
        user_id: Uuid,
        avatar_hash: String,
    ) {
        let requested_hash = avatar_hash;
        if requested_hash.trim().is_empty() {
            return;
        }
        if self.state.has_avatar_image(user_id, &requested_hash) {
            return;
        }
        if !self
            .picker
            .in_flight_avatars
            .insert((user_id, requested_hash.clone()))
        {
            return;
        }

        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        let sem = Arc::clone(&self.picker.avatar_sem);
        let attachment_cache = self.state.attachment_cache.clone();

        tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                let _ = tx.send(PickerBgEnvelope {
                    session_epoch,
                    event: PickerBgEvent::AvatarLoaded {
                        user_id,
                        requested_hash,
                        actual_hash: String::new(),
                        result: Err("avatar semaphore closed".to_string()),
                    },
                });
                return;
            };
            let cached = if let Some(cache) = attachment_cache.clone() {
                let hash_for_read = requested_hash.clone();
                tokio::task::spawn_blocking(move || cache.get_avatar(user_id, &hash_for_read))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            } else {
                None
            };

            let (actual_hash, bytes_res) = match cached {
                Some(bytes) => (requested_hash.clone(), Ok(bytes)),
                None => {
                    let stored_meta = if let Some(cache) = attachment_cache.clone() {
                        tokio::task::spawn_blocking(move || cache.get_avatar_etag(user_id))
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .flatten()
                    } else {
                        None
                    };
                    let if_none_match = stored_meta.as_ref().map(|(etag, _)| etag.as_str());
                    match http
                        .download_avatar_conditional(user_id, if_none_match)
                        .await
                    {
                        Ok(crate::http_client::AvatarFetchOutcome::NotModified) => {
                            let reused = if let Some((cache, (_, cached_hash))) =
                                attachment_cache.clone().zip(stored_meta)
                            {
                                let hash_clone = cached_hash.clone();
                                tokio::task::spawn_blocking(move || {
                                    cache.get_avatar(user_id, &hash_clone)
                                })
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .flatten()
                                .map(|bytes| (cached_hash, bytes))
                            } else {
                                None
                            };
                            if let Some((cached_hash, bytes)) = reused {
                                (cached_hash, Ok(bytes))
                            } else {
                                // Disk entry missing despite 304; refetch unconditionally.
                                match http.download_avatar_conditional(user_id, None).await {
                                    Ok(crate::http_client::AvatarFetchOutcome::Downloaded {
                                        bytes,
                                        etag,
                                    }) => {
                                        let computed_hash = sha256_hex(&bytes);
                                        if is_valid_avatar_hash(&computed_hash) {
                                            if let Some(cache) = attachment_cache {
                                                let _ = cache
                                                    .put_avatar_background(
                                                        user_id,
                                                        computed_hash.clone(),
                                                        bytes.clone(),
                                                    )
                                                    .await;
                                                if let Some(etag) = etag {
                                                    let _ = cache
                                                        .put_avatar_etag_background(
                                                            user_id,
                                                            etag,
                                                            computed_hash.clone(),
                                                        )
                                                        .await;
                                                }
                                            }
                                            (computed_hash, Ok(bytes))
                                        } else {
                                            (
                                                String::new(),
                                                Err("computed avatar hash is invalid".to_string()),
                                            )
                                        }
                                    }
                                    Ok(crate::http_client::AvatarFetchOutcome::NotModified) => (
                                        String::new(),
                                        Err("unexpected 304 on unconditional avatar fetch"
                                            .to_string()),
                                    ),
                                    Err(err) => (String::new(), Err(err.to_string())),
                                }
                            }
                        }
                        Ok(crate::http_client::AvatarFetchOutcome::Downloaded { bytes, etag }) => {
                            let computed_hash = sha256_hex(&bytes);
                            if is_valid_avatar_hash(&computed_hash) {
                                if let Some(cache) = attachment_cache {
                                    let _ = cache
                                        .put_avatar_background(
                                            user_id,
                                            computed_hash.clone(),
                                            bytes.clone(),
                                        )
                                        .await;
                                    if let Some(etag) = etag {
                                        let _ = cache
                                            .put_avatar_etag_background(
                                                user_id,
                                                etag,
                                                computed_hash.clone(),
                                            )
                                            .await;
                                    }
                                }
                                (computed_hash, Ok(bytes))
                            } else {
                                (
                                    String::new(),
                                    Err("computed avatar hash is invalid".to_string()),
                                )
                            }
                        }
                        Err(err) => (String::new(), Err(err.to_string())),
                    }
                }
            };

            let result = match bytes_res {
                Ok(bytes) => AttachmentCache::decode_image_background(bytes, None, None)
                    .await
                    .map_err(|err| err.to_string()),
                Err(err) => Err(err),
            };

            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::AvatarLoaded {
                    user_id,
                    requested_hash,
                    actual_hash,
                    result,
                },
            });
        });
    }

    /// Uploads a new avatar for the current user.
    pub(super) fn spawn_upload_my_avatar(
        &mut self,
        http: HttpClient,
        bytes: Vec<u8>,
        filename: String,
    ) {
        if self.state.avatar_uploading {
            return;
        }
        self.state.avatar_uploading = true;
        self.state.avatar_error = None;
        self.commit();

        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        tokio::spawn(async move {
            let result = http.upload_avatar(bytes, &filename).await;
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::AvatarUploadFinished { result },
            });
        });
    }

    /// Deletes the current user's avatar.
    pub(super) fn spawn_delete_my_avatar(&mut self, http: HttpClient) {
        if self.state.avatar_uploading {
            return;
        }
        self.state.avatar_uploading = true;
        self.state.avatar_error = None;
        self.commit();

        let tx = self.picker.bg_tx.clone();
        let session_epoch = self.session_epoch;
        tokio::spawn(async move {
            let result = http.delete_avatar().await;
            let _ = tx.send(PickerBgEnvelope {
                session_epoch,
                event: PickerBgEvent::AvatarDeleteFinished { result },
            });
        });
    }

    pub(super) async fn handle_picker_bg_event(&mut self, env: PickerBgEnvelope) {
        if env.session_epoch != self.session_epoch || self.http.is_none() {
            return;
        }
        match env.event {
            PickerBgEvent::GifCatalogLoaded {
                request_seq,
                query,
                result,
            } => {
                if request_seq != self.picker.gif_request_seq || self.state.gif_query != query {
                    return;
                }
                self.state.gif_loading = false;
                match result {
                    Ok(mut resp) => {
                        self.state.gif_configured = resp.configured;
                        resp.items.truncate(MAX_CATALOG_ITEMS);
                        self.state.gif_items = resp.items;
                        if !resp.has_next
                            || resp.next_page <= 1
                            || self.state.gif_items.len() >= MAX_CATALOG_ITEMS
                        {
                            self.state.gif_has_next = false;
                            self.state.gif_next_page = 0;
                        } else {
                            self.state.gif_has_next = true;
                            self.state.gif_next_page = resp.next_page;
                        }
                        self.state.gif_error = None;
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.gif_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::GifCatalogMoreLoaded {
                request_seq,
                requested_page,
                result,
            } => {
                if request_seq != self.picker.gif_request_seq {
                    return;
                }
                self.state.gif_loading_more = false;
                match result {
                    Ok(resp) => {
                        self.state.gif_configured = resp.configured;
                        let mut seen: HashSet<String> = self
                            .state
                            .gif_items
                            .iter()
                            .map(|item| item.id.clone())
                            .collect();
                        let mut added = 0usize;
                        for item in resp.items {
                            if self.state.gif_items.len() >= MAX_CATALOG_ITEMS {
                                break;
                            }
                            if seen.insert(item.id.clone()) {
                                self.state.gif_items.push(item);
                                added += 1;
                            }
                        }
                        if added == 0
                            || !resp.has_next
                            || resp.next_page <= requested_page
                            || self.state.gif_items.len() >= MAX_CATALOG_ITEMS
                        {
                            self.state.gif_has_next = false;
                            self.state.gif_next_page = 0;
                        } else {
                            self.state.gif_has_next = true;
                            self.state.gif_next_page = resp.next_page;
                        }
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.gif_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::GifCategoriesLoaded { seq, result } => {
                if seq != self.picker.gif_categories_seq {
                    return;
                }
                self.state.gif_categories_loading = false;
                match result {
                    Ok(resp) => {
                        if resp.configured || self.state.gif_items.is_empty() {
                            self.state.gif_configured = resp.configured;
                        }
                        self.state.gif_categories = resp.categories;
                        self.state.gif_categories_loaded = true;
                        self.state.gif_categories_error = None;
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.gif_categories_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::FavoritesLoaded { seq, result } => {
                if seq != self.picker.gif_favorites_seq {
                    return;
                }
                match result {
                    Ok(favorites) => {
                        self.state.gif_favorites = dedup_favorite_gifs(favorites);
                        self.state.gif_favorites_loaded = true;
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to load favorite GIFs", err)
                            .await;
                    }
                }
            }
            PickerBgEvent::FavoriteAdded { gif_key, result } => {
                self.picker.in_flight_favorite_keys.remove(&gif_key);
                self.picker.gif_favorites_seq = self.picker.gif_favorites_seq.saturating_add(1);
                match result {
                    Ok(favorite) => {
                        let mut updated = Vec::with_capacity(self.state.gif_favorites.len() + 1);
                        updated.push(favorite);
                        updated.extend(std::mem::take(&mut self.state.gif_favorites));
                        self.state.gif_favorites = dedup_favorite_gifs(updated);
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to save favorite GIF", err)
                            .await;
                    }
                }
            }
            PickerBgEvent::FavoriteRemoved { gif_key, result } => {
                self.picker.in_flight_favorite_keys.remove(&gif_key);
                self.picker.gif_favorites_seq = self.picker.gif_favorites_seq.saturating_add(1);
                match result {
                    Ok(()) => {
                        self.state.gif_favorites.retain(|f| f.gif_key != gif_key);
                        self.commit();
                    }
                    Err(err) => {
                        self.handle_http_failure("Failed to remove favorite GIF", err)
                            .await;
                    }
                }
            }
            PickerBgEvent::PreviewCompactLoaded {
                key,
                compressed,
                first_frame,
                is_animated,
            } => {
                if !is_animated {
                    self.picker.in_flight_gif_promotions.remove(&key);
                }
                self.state
                    .insert_gif_preview_compact(key, compressed, first_frame, is_animated);
                self.commit();
            }
            PickerBgEvent::PreviewAnimatedLoaded { key, decoded } => {
                self.picker.in_flight_gif_promotions.remove(&key);
                self.state.insert_gif_preview_animated(key, decoded);
                self.commit();
            }
            PickerBgEvent::PreviewPromotionFailed { key } => {
                self.picker.in_flight_gif_promotions.remove(&key);
            }
            PickerBgEvent::PreviewFailed { key, error } => {
                self.picker.in_flight_gif_promotions.remove(&key);
                self.state.set_gif_preview_failed(key, error);
                self.commit();
            }
            PickerBgEvent::GifSent { result } => match result {
                Ok(msg) => {
                    let chat_id = msg.chat_id;
                    self.state.on_send_message_ack(msg);
                    if self
                        .state
                        .has_newer_by_chat
                        .get(&chat_id)
                        .copied()
                        .unwrap_or(false)
                        && let Some(http) = self.http.clone()
                    {
                        self.jump_to_latest(&http, chat_id).await;
                    } else {
                        self.publish_snapshot();
                    }
                }
                Err(err) => {
                    self.handle_http_failure("Failed to send GIF", err).await;
                }
            },
            PickerBgEvent::StickerCatalogLoaded {
                request_seq,
                query,
                result,
            } => {
                if request_seq != self.picker.sticker_request_seq
                    || self.state.sticker_active_query != query
                {
                    return;
                }
                self.state.sticker_loading = false;
                match result {
                    Ok(mut resp) => {
                        self.state.sticker_configured = resp.configured;
                        resp.items.truncate(MAX_CATALOG_ITEMS);
                        self.state.sticker_items = resp.items;
                        if !resp.has_next
                            || resp.next_page <= 1
                            || self.state.sticker_items.len() >= MAX_CATALOG_ITEMS
                        {
                            self.state.sticker_has_next = false;
                            self.state.sticker_next_page = 0;
                        } else {
                            self.state.sticker_has_next = true;
                            self.state.sticker_next_page = resp.next_page;
                        }
                        self.state.sticker_error = None;
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.sticker_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::StickerCatalogMoreLoaded {
                request_seq,
                requested_page,
                result,
            } => {
                if request_seq != self.picker.sticker_request_seq {
                    return;
                }
                self.state.sticker_loading_more = false;
                match result {
                    Ok(resp) => {
                        self.state.sticker_configured = resp.configured;
                        let mut seen: HashSet<String> = self
                            .state
                            .sticker_items
                            .iter()
                            .map(|item| item.id.clone())
                            .collect();
                        let mut added = 0usize;
                        for item in resp.items {
                            if self.state.sticker_items.len() >= MAX_CATALOG_ITEMS {
                                break;
                            }
                            if seen.insert(item.id.clone()) {
                                self.state.sticker_items.push(item);
                                added += 1;
                            }
                        }
                        if added == 0
                            || !resp.has_next
                            || resp.next_page <= requested_page
                            || self.state.sticker_items.len() >= MAX_CATALOG_ITEMS
                        {
                            self.state.sticker_has_next = false;
                            self.state.sticker_next_page = 0;
                        } else {
                            self.state.sticker_has_next = true;
                            self.state.sticker_next_page = resp.next_page;
                        }
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.sticker_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::StickerSent { result } => match result {
                Ok(msg) => {
                    let chat_id = msg.chat_id;
                    self.state.on_send_message_ack(msg);
                    if self
                        .state
                        .has_newer_by_chat
                        .get(&chat_id)
                        .copied()
                        .unwrap_or(false)
                        && let Some(http) = self.http.clone()
                    {
                        self.jump_to_latest(&http, chat_id).await;
                    } else {
                        self.publish_snapshot();
                    }
                }
                Err(err) => {
                    self.handle_http_failure("Failed to send sticker", err)
                        .await;
                }
            },
            PickerBgEvent::AvatarLoaded {
                user_id,
                requested_hash,
                actual_hash,
                result,
            } => {
                self.picker
                    .in_flight_avatars
                    .remove(&(user_id, requested_hash));
                match result {
                    Ok(decoded) => {
                        if is_valid_avatar_hash(&actual_hash) {
                            self.state
                                .insert_avatar_image(user_id, actual_hash, decoded);
                            self.commit();
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%user_id, error = %err, "failed to load user avatar");
                    }
                }
            }
            PickerBgEvent::AvatarUploadFinished { result } => {
                self.state.avatar_uploading = false;
                match result {
                    Ok(user) => {
                        let user_id = user.id;
                        let new_hash = user.avatar_hash.clone();
                        self.state.apply_me_updated(user);
                        self.state.avatar_error = None;
                        self.commit();
                        if let (Some(http), Some(hash)) = (self.http.clone(), new_hash) {
                            self.spawn_request_user_avatar(http, user_id, hash);
                        }
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.avatar_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
            PickerBgEvent::AvatarDeleteFinished { result } => {
                self.state.avatar_uploading = false;
                match result {
                    Ok(user) => {
                        self.state.apply_me_updated(user);
                        self.state.avatar_error = None;
                        self.commit();
                    }
                    Err(err) if err.is_session_revoked() => {
                        self.handle_session_revoked(err.to_string()).await;
                    }
                    Err(err) => {
                        self.state.avatar_error = Some(err.to_string());
                        self.commit();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rudis_proto::{GifCategoryDto, GifItemDto, StickerItemDto};
    use tokio::sync::watch;

    use super::*;
    use crate::runtime::{CoreRuntimeConfig, SharedRenderTelemetry, WorkerDeps};
    use crate::store::AppState;
    use crate::traits::{
        CountingUiWaker, InMemorySecretStore, InMemoryStorage, MockMediaEngine,
        NoopNotificationSink,
    };
    use crate::ui_contract::AppStateSnapshot;

    fn make_test_worker() -> (CoreWorker, watch::Receiver<Arc<AppStateSnapshot>>) {
        let state = AppState::new();
        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(state.snapshot()));
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_meta_notify_tx, meta_notify_rx) = mpsc::unbounded_channel();
        let deps = WorkerDeps {
            storage: Arc::new(InMemoryStorage::new()),
            secret_store: Arc::new(InMemorySecretStore::new()),
            media: Arc::new(MockMediaEngine::new()),
            notifications: Arc::new(NoopNotificationSink),
            waker: Arc::new(CountingUiWaker::new()),
            snapshot_tx,
            cmd_rx,
            render_telemetry: Arc::new(SharedRenderTelemetry::default()),
            client_log_path: Arc::new(Mutex::new(None)),
            telemetry_retry_base_delay: Arc::new(Mutex::new(
                crate::telemetry::DEFAULT_TELEMETRY_RETRY_BASE_DELAY,
            )),
            effective_network_mode: Arc::new(Mutex::new(rudis_proto::EffectiveNetworkMode::Normal)),
            meta_notify_rx,
            startup_stored_session: Ok(None),
        };
        let mut worker = CoreWorker::new(state, deps, CoreRuntimeConfig::default());
        worker.http = Some(HttpClient::new("http://127.0.0.1:1").expect("valid client"));
        (worker, snapshot_rx)
    }

    fn sample_gif(id: &str) -> GifItemDto {
        GifItemDto {
            id: id.to_string(),
            title: format!("gif-{id}"),
            gif_url: format!("https://example.com/{id}.gif"),
            preview_url: format!("https://example.com/{id}.webp"),
            width: 100,
            height: 100,
        }
    }

    fn sample_sticker(id: &str) -> StickerItemDto {
        StickerItemDto {
            id: id.to_string(),
            title: format!("sticker-{id}"),
            sticker_url: format!("https://example.com/{id}.webp"),
            preview_url: format!("https://example.com/{id}-preview.webp"),
            width: 128,
            height: 128,
        }
    }

    #[tokio::test]
    async fn avatar_loaded_uses_actual_hash_and_clears_requested_in_flight() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(is_valid_avatar_hash(&sha256_hex(b"avatar-bytes")));

        let (mut worker, _snap_rx) = make_test_worker();
        let user_id = Uuid::new_v4();
        let requested_hash =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let actual_hash =
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        worker
            .picker
            .in_flight_avatars
            .insert((user_id, requested_hash.clone()));

        let decoded = Arc::new(DecodedRgba {
            w: 1,
            h: 1,
            has_alpha: true,
            rgba: vec![0, 0, 0, 255],
            frames: Vec::new(),
        });
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::AvatarLoaded {
                    user_id,
                    requested_hash: requested_hash.clone(),
                    actual_hash: actual_hash.clone(),
                    result: Ok(decoded),
                },
            })
            .await;

        assert!(
            !worker
                .picker
                .in_flight_avatars
                .contains(&(user_id, requested_hash.clone()))
        );
        assert!(!worker.state.has_avatar_image(user_id, &requested_hash));
        assert!(worker.state.has_avatar_image(user_id, &actual_hash));
    }

    #[tokio::test]
    async fn gif_catalog_more_stops_on_empty_duplicate_non_advancing_and_cap() {
        let (mut worker, _snap_rx) = make_test_worker();
        let seq = worker.picker.gif_request_seq;
        worker.state.gif_items = vec![sample_gif("g1")];
        worker.state.gif_has_next = true;
        worker.state.gif_next_page = 2;

        // Duplicate-only page (added == 0) must stop pagination.
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::GifCatalogMoreLoaded {
                    request_seq: seq,
                    requested_page: 2,
                    result: Ok(GifSearchResponse {
                        configured: true,
                        items: vec![sample_gif("g1")],
                        has_next: true,
                        next_page: 3,
                    }),
                },
            })
            .await;
        assert!(!worker.state.gif_has_next);
        assert_eq!(worker.state.gif_next_page, 0);
        assert_eq!(worker.state.gif_items.len(), 1);

        // Non-advancing next_page <= requested_page must stop pagination.
        worker.state.gif_has_next = true;
        worker.state.gif_next_page = 2;
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::GifCatalogMoreLoaded {
                    request_seq: seq,
                    requested_page: 2,
                    result: Ok(GifSearchResponse {
                        configured: true,
                        items: vec![sample_gif("g2")],
                        has_next: true,
                        next_page: 2,
                    }),
                },
            })
            .await;
        assert_eq!(worker.state.gif_items.len(), 2);
        assert!(!worker.state.gif_has_next);
        assert_eq!(worker.state.gif_next_page, 0);

        // Cap at MAX_CATALOG_ITEMS (400) must stop pagination and not exceed limit.
        worker.state.gif_items = (0..(MAX_CATALOG_ITEMS - 1))
            .map(|i| sample_gif(&format!("cap-{i}")))
            .collect();
        worker.state.gif_has_next = true;
        worker.state.gif_next_page = 10;
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::GifCatalogMoreLoaded {
                    request_seq: seq,
                    requested_page: 10,
                    result: Ok(GifSearchResponse {
                        configured: true,
                        items: vec![sample_gif("extra-1"), sample_gif("extra-2")],
                        has_next: true,
                        next_page: 11,
                    }),
                },
            })
            .await;
        assert_eq!(worker.state.gif_items.len(), MAX_CATALOG_ITEMS);
        assert!(!worker.state.gif_has_next);
        assert_eq!(worker.state.gif_next_page, 0);
    }

    #[tokio::test]
    async fn sticker_catalog_more_stops_on_duplicate_non_advancing_and_cap() {
        let (mut worker, _snap_rx) = make_test_worker();
        let seq = worker.picker.sticker_request_seq;
        worker.state.sticker_items = vec![sample_sticker("s1")];
        worker.state.sticker_has_next = true;
        worker.state.sticker_next_page = 2;

        // Empty page (added == 0) must stop pagination.
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::StickerCatalogMoreLoaded {
                    request_seq: seq,
                    requested_page: 2,
                    result: Ok(StickerSearchResponse {
                        configured: true,
                        items: Vec::new(),
                        has_next: true,
                        next_page: 3,
                    }),
                },
            })
            .await;
        assert!(!worker.state.sticker_has_next);
        assert_eq!(worker.state.sticker_next_page, 0);

        // Cap at MAX_CATALOG_ITEMS (400).
        worker.state.sticker_items = (0..(MAX_CATALOG_ITEMS - 1))
            .map(|i| sample_sticker(&format!("scap-{i}")))
            .collect();
        worker.state.sticker_has_next = true;
        worker.state.sticker_next_page = 5;
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::StickerCatalogMoreLoaded {
                    request_seq: seq,
                    requested_page: 5,
                    result: Ok(StickerSearchResponse {
                        configured: true,
                        items: vec![sample_sticker("s-extra-1"), sample_sticker("s-extra-2")],
                        has_next: true,
                        next_page: 6,
                    }),
                },
            })
            .await;
        assert_eq!(worker.state.sticker_items.len(), MAX_CATALOG_ITEMS);
        assert!(!worker.state.sticker_has_next);
        assert_eq!(worker.state.sticker_next_page, 0);
    }

    #[tokio::test]
    async fn gif_categories_seq_drops_stale_allows_retry_and_preserves_loaded_catalog() {
        let (mut worker, _snap_rx) = make_test_worker();
        let http = worker.http.clone().expect("http client");

        // When unconfigured, a stuck `gif_categories_loading` must not block restart.
        worker.state.gif_categories_loading = true;
        worker.state.gif_configured = false;
        let seq_before = worker.picker.gif_categories_seq;
        worker.spawn_gif_categories(http);
        assert_eq!(worker.picker.gif_categories_seq, seq_before + 1);

        // Stale response with old seq must be dropped.
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::GifCategoriesLoaded {
                    seq: seq_before,
                    result: Ok(GifCategoriesResponse {
                        configured: false,
                        categories: Vec::new(),
                    }),
                },
            })
            .await;
        assert!(worker.state.gif_categories_loading);
        assert!(!worker.state.gif_categories_loaded);

        // When catalog is already loaded, `configured: false` must not clobber `gif_configured = true`.
        worker.state.gif_configured = true;
        worker.state.gif_items = vec![sample_gif("loaded-1")];
        worker
            .handle_picker_bg_event(PickerBgEnvelope {
                session_epoch: worker.session_epoch,
                event: PickerBgEvent::GifCategoriesLoaded {
                    seq: worker.picker.gif_categories_seq,
                    result: Ok(GifCategoriesResponse {
                        configured: false,
                        categories: vec![GifCategoryDto {
                            name: "Cats".to_string(),
                            query: "cats".to_string(),
                            preview_url: String::new(),
                        }],
                    }),
                },
            })
            .await;
        assert!(worker.state.gif_configured);
        assert!(!worker.state.gif_categories_loading);
        assert!(worker.state.gif_categories_loaded);
        assert_eq!(worker.state.gif_categories.len(), 1);

        // Session reset must bump gif_categories_seq so previous responses are ignored.
        let before_reset = worker.picker.gif_categories_seq;
        worker.picker.reset_for_session();
        assert_eq!(worker.picker.gif_categories_seq, before_reset + 1);
    }

    #[tokio::test]
    async fn spawn_gif_catalog_clears_stale_items_on_query_change() {
        let (mut worker, _snap_rx) = make_test_worker();
        let http = worker.http.clone().expect("http client");

        worker.state.gif_query = String::new();
        worker.state.gif_active_query = String::new();
        worker.state.gif_items = vec![sample_gif("trend-1")];
        worker.state.gif_has_next = true;
        worker.state.gif_next_page = 2;

        // Switching from Trending ("") to a category/search query must clear stale items immediately.
        worker.spawn_gif_catalog(http.clone(), "cats".to_string());
        assert!(worker.state.gif_items.is_empty());
        assert!(worker.state.gif_loading);
        assert_eq!(worker.state.gif_query, "cats");
        assert_eq!(worker.state.gif_active_query, "cats");
        assert!(!worker.state.gif_has_next);
        assert_eq!(worker.state.gif_next_page, 0);

        // Refreshing the same query preserves existing items while loading.
        worker.state.gif_items = vec![sample_gif("cat-1")];
        worker.spawn_gif_catalog(http, "cats".to_string());
        assert_eq!(worker.state.gif_items.len(), 1);
        assert!(worker.state.gif_loading);
    }
}
