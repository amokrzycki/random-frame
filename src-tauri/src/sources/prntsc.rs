use crate::error::{AppError, ErrorKind};
use crate::persistence::{
    activity_day, day_key, ExplorationOutcome, ExplorationStore, PersistentState, SeenStore,
};
use chrono::Local;
use reqwest::{redirect::Policy, Client};
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

mod fetch;
mod id;
mod parser;

use id::make_id;
pub(crate) use id::{item_id_value, value_to_base36, LEGACY_MAX_VALUE};
pub use id::{nearby_window, validate_item_id, NearbyWindow};
pub use parser::is_allowed_image_url;

pub(crate) const MAX_IMAGE_BYTES: usize = 15_000_000;
const MAX_IMAGE_BYTES_U64: u64 = 15_000_000;
const MAX_PAGE_BYTES: usize = 1_048_576;
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/128 Safari/537.36";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RandomItem {
    pub id: String,
    pub source: String,
    pub source_page_url: String,
    pub mime_type: String,
}

#[derive(Clone, Debug)]
struct ResolvedItem {
    id: String,
    media_url: String,
    source_page_url: String,
}

#[derive(Clone, Debug)]
pub struct FetchedFrame {
    pub item: RandomItem,
    pub bytes: Arc<Vec<u8>>,
}

pub enum FetchOutcome {
    Fetched(FetchedFrame),
    ConfirmedUnavailable { reason: String },
}
impl FetchOutcome {
    pub(crate) fn into_frame(self) -> Result<FetchedFrame, AppError> {
        match self {
            Self::Fetched(frame) => Ok(frame),
            Self::ConfirmedUnavailable { reason } => {
                Err(AppError::new(ErrorKind::NotFound, reason))
            }
        }
    }
}

#[derive(Default)]
struct ResolvedCache {
    values: HashMap<String, String>,
    order: VecDeque<String>,
}

impl ResolvedCache {
    fn remove(&mut self, id: &str) {
        self.values.remove(id);
        self.order.retain(|key| key != id);
    }
    fn insert(&mut self, id: String, url: String) {
        if self.values.insert(id.clone(), url).is_none() {
            self.order.push_back(id);
        }
        if self.values.len() > 100 {
            if let Some(oldest) = self.order.pop_front() {
                self.values.remove(&oldest);
            }
        }
    }
}

#[derive(Clone)]
pub struct Prntsc {
    client: Client,
    #[cfg(test)]
    test_base: Option<String>,
    explored: Arc<ExplorationStore>,
    seen: Arc<SeenStore>,
    data: Arc<PersistentState>,
    resolved: Arc<Mutex<ResolvedCache>>,
    fetches: Arc<fetch::Fetches>,
}

impl Prntsc {
    pub fn new(data: Arc<PersistentState>) -> Result<Self, AppError> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(Policy::none())
            .build()
            .map_err(AppError::network)?;
        Ok(Self {
            client,
            #[cfg(test)]
            test_base: None,
            explored: Arc::clone(&data.explored),
            seen: Arc::clone(&data.seen),
            data,
            resolved: Arc::new(Mutex::new(ResolvedCache::default())),
            fetches: Arc::new(fetch::Fetches::default()),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_base(mut self, base: String) -> Self {
        self.test_base = Some(base);
        self
    }

    pub async fn get_random_frame(&self) -> Result<FetchedFrame, AppError> {
        let id = pick_unexplored_id(&self.explored, &self.seen, make_id)?;
        let result = self.get_frame(&id).await;
        reject_newly_known(&self.explored, &self.seen, item_id_value(&id)?, result)
    }

    pub async fn get_frame(&self, id: &str) -> Result<FetchedFrame, AppError> {
        let value = item_id_value(id)?;
        let result = self.fetch_outcome(id, false, false).await?.into_frame();
        if classify_rejection(&result) {
            record_exploration(
                &self.data,
                value,
                ExplorationOutcome::Rejected,
                &day_key(activity_day(&Local::now())),
            )?;
        }
        result
    }

    pub async fn get_thumbnail(&self, id: &str) -> Result<FetchedFrame, AppError> {
        // Reopening History/Saved retries previews once the shared cooldown has elapsed.
        self.fetch_outcome(id, true, true).await?.into_frame()
    }

    pub async fn fetch_outcome(
        &self,
        id: &str,
        preview: bool,
        retry: bool,
    ) -> Result<FetchOutcome, AppError> {
        match self.raw_frame(id, preview, retry).await {
            Ok(frame) => Ok(FetchOutcome::Fetched(frame)),
            Err(error)
                if error.is_upstream_status(reqwest::StatusCode::NOT_FOUND)
                    || error.is_upstream_status(reqwest::StatusCode::GONE) =>
            {
                Ok(FetchOutcome::ConfirmedUnavailable {
                    reason: error.message,
                })
            }
            Err(error) => Err(error),
        }
    }

    async fn resolve_item(&self, id: &str) -> Result<ResolvedItem, AppError> {
        validate_item_id(id)?;
        let source_page_url = format!("https://prnt.sc/{id}");
        let cached = self
            .resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values
            .get(id)
            .cloned();
        if let Some(media_url) = cached {
            return Ok(ResolvedItem {
                id: id.to_owned(),
                media_url,
                source_page_url,
            });
        }

        #[cfg(test)]
        let page_url = self.test_base.as_ref().map_or_else(
            || source_page_url.clone(),
            |base| format!("{base}/page/{id}"),
        );
        #[cfg(not(test))]
        let page_url = source_page_url.clone();
        let mut page = self
            .client
            .get(&page_url)
            .header("accept", "text/html,application/xhtml+xml")
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(AppError::network)?;
        if !page.status().is_success() {
            return Err(AppError::upstream_response("Prnt.sc", &page));
        }
        let content_type = page
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.starts_with("text/html") {
            return Err(AppError::new(
                ErrorKind::InvalidResponse,
                "The source page did not return HTML",
            ));
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = page.chunk().await.map_err(AppError::network)? {
            if body.len() + chunk.len() > MAX_PAGE_BYTES {
                return Err(AppError::new(
                    ErrorKind::InvalidResponse,
                    "The source page was too large",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let html = String::from_utf8_lossy(&body).into_owned();
        let media_url = match parser::parse_page(&html) {
            parser::PageOutcome::Image(url) => url,
            parser::PageOutcome::Challenge => {
                return Err(AppError::new(
                    ErrorKind::InvalidResponse,
                    "The source returned a challenge page",
                ))
            }
            parser::PageOutcome::Unrecognized => {
                return Err(AppError::new(
                    ErrorKind::InvalidResponse,
                    "The source page did not identify an image",
                ))
            }
        };
        self.resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned(), media_url.clone());
        Ok(ResolvedItem {
            id: id.to_owned(),
            media_url,
            source_page_url,
        })
    }

    async fn fetch_asset(&self, item: ResolvedItem) -> Result<FetchedFrame, AppError> {
        if !is_allowed_image_url(&item.media_url) {
            return Err(AppError::new(
                ErrorKind::InvalidResponse,
                "The source returned an untrusted image address",
            ));
        }
        #[cfg(test)]
        let asset_url = self.test_base.as_ref().map_or_else(
            || item.media_url.clone(),
            |base| format!("{base}/asset/{}", item.id),
        );
        #[cfg(not(test))]
        let asset_url = item.media_url.clone();
        let mut response = self
            .client
            .get(&asset_url)
            .header("accept", "image/avif,image/webp,image/png,image/jpeg,*/*")
            .header("referer", &item.source_page_url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(AppError::network)?;
        if !response.status().is_success() {
            return Err(AppError::upstream_response("The image host", &response));
        }
        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        if !mime_type.to_ascii_lowercase().starts_with("image/") {
            // Terminal rejection: assumes a non-image response is permanent, not a transient CDN hiccup.
            return Err(AppError::new(
                ErrorKind::InvalidResponse,
                "The source did not return a valid image",
            ));
        }
        if let Some(length) = response.content_length() {
            if length > MAX_IMAGE_BYTES_U64 {
                return Err(image_too_large());
            }
        }

        let mut bytes = Vec::with_capacity(
            response
                .content_length()
                .and_then(|length| usize::try_from(length).ok())
                .unwrap_or(0)
                .min(MAX_IMAGE_BYTES),
        );
        while let Some(chunk) = response.chunk().await.map_err(AppError::network)? {
            validate_image_size(bytes.len() + chunk.len())?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(FetchedFrame {
            item: RandomItem {
                id: item.id,
                source: "prntsc".to_owned(),
                source_page_url: item.source_page_url,
                mime_type,
            },
            bytes: Arc::new(bytes),
        })
    }
}

// 32 retries covers reroll odds until the space is nearly exhausted.
fn pick_unexplored_id(
    explored: &ExplorationStore,
    seen: &SeenStore,
    mut make_candidate: impl FnMut() -> String,
) -> Result<String, AppError> {
    for _ in 0..32 {
        let candidate = make_candidate();
        match item_id_value(&candidate) {
            Ok(value) if !explored.contains(value) && !seen.contains(value) => {
                return Ok(candidate)
            }
            _ => {}
        }
    }
    Err(no_new_frame())
}

fn reject_newly_known(
    explored: &ExplorationStore,
    seen: &SeenStore,
    id: u64,
    result: Result<FetchedFrame, AppError>,
) -> Result<FetchedFrame, AppError> {
    let frame = result?;
    if explored.contains(id) || seen.contains(id) {
        return Err(no_new_frame());
    }
    Ok(frame)
}

fn no_new_frame() -> AppError {
    AppError::new(ErrorKind::NoNewFrame, "No new frame was found; try again")
}

fn classify_rejection<T>(result: &Result<T, AppError>) -> bool {
    matches!(result, Err(error) if error.is_classified_source_outcome())
}

/// Counts an outcome once per unique id, so revisits re-fetched via `get_frame` never reach activity.
fn record_exploration(
    data: &PersistentState,
    value: u64,
    outcome: ExplorationOutcome,
    day: &str,
) -> Result<(), AppError> {
    let at_ms = u64::try_from(Local::now().timestamp_millis()).map_err(AppError::persistence)?;
    data.discover(value, outcome, at_ms, day)
}

#[cfg(test)]
fn outcome_is_explored<T>(result: &Result<T, AppError>) -> bool {
    classify_rejection(result)
}

fn validate_image_size(size: usize) -> Result<(), AppError> {
    if size > MAX_IMAGE_BYTES {
        Err(image_too_large())
    } else {
        Ok(())
    }
}

fn image_too_large() -> AppError {
    AppError::new(ErrorKind::ImageTooLarge, "The image is too large")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_resolved_url_cache_at_one_hundred_entries() {
        let mut cache = ResolvedCache::default();
        for index in 0..101 {
            cache.insert(
                format!("{index:06}"),
                format!("https://i.imgur.com/{index}.png"),
            );
        }
        assert_eq!(cache.values.len(), 100);
        assert!(!cache.values.contains_key("000000"));
        assert!(cache.values.contains_key("000100"));
    }

    #[test]
    fn rejects_images_over_fifteen_megabytes() {
        assert!(validate_image_size(MAX_IMAGE_BYTES).is_ok());
        assert!(matches!(
            validate_image_size(MAX_IMAGE_BYTES + 1),
            Err(AppError {
                kind: ErrorKind::ImageTooLarge,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn page_responses_must_be_html_and_bounded() -> Result<(), Box<dyn std::error::Error>> {
        use crate::test_support::{application_request, probe, ApplicationRequest};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let directory = temp_store_directory("page-policy");
        let data = Arc::new(PersistentState::new(&directory)?);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let base = format!("http://{address}");
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let count = count.clone();
                tokio::spawn(async move {
                    let mut request = [0; 1024];
                    let n = stream.read(&mut request).await.unwrap_or(0);
                    let response: Vec<u8> = match application_request(&String::from_utf8_lossy(
                        &request[..n],
                    )) {
                        Some((ApplicationRequest::Page, _)) => {
                            let seen = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            if seen == 0 {
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope".to_vec()
                            } else {
                                let body = vec![b'x'; MAX_PAGE_BYTES + 1];
                                let mut response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                )
                                .into_bytes();
                                response.extend_from_slice(&body);
                                response
                            }
                        }
                        Some((ApplicationRequest::Asset, _)) => {
                            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec()
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                    let _ = stream.write_all(&response).await;
                });
            }
        });
        probe(&address).await?;
        let source = Prntsc::new(data)?.with_test_base(base);
        let first = source
            .get_frame("abc123")
            .await
            .err()
            .ok_or("expected a rejection")?;
        assert_eq!(first.kind, ErrorKind::InvalidResponse);
        assert_eq!(first.message, "The source page did not return HTML");
        let second = source
            .get_frame("abc124")
            .await
            .err()
            .ok_or("expected a rejection")?;
        assert_eq!(second.kind, ErrorKind::InvalidResponse);
        assert_eq!(second.message, "The source page was too large");
        server.abort();
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn records_rejections_but_not_fetch_success_or_transient_failures() {
        let valid: Result<(), AppError> = Ok(());
        let rejected: Result<(), AppError> = Err(AppError::new(
            ErrorKind::InvalidResponse,
            "rejected by parser",
        ));
        let placeholder: Result<(), AppError> =
            Err(AppError::new(ErrorKind::NotFound, "placeholder"));
        let timeout: Result<(), AppError> = Err(AppError::new(ErrorKind::Timeout, "timeout"));
        let limited: Result<(), AppError> = Err(AppError::upstream(
            "Prnt.sc",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ));
        let server_error: Result<(), AppError> = Err(AppError::upstream(
            "Prnt.sc",
            reqwest::StatusCode::BAD_GATEWAY,
        ));

        assert!(!outcome_is_explored(&valid));
        assert!(!outcome_is_explored(&rejected));
        assert!(outcome_is_explored(&placeholder));
        assert!(!outcome_is_explored(&timeout));
        assert!(!outcome_is_explored(&limited));
        assert!(!outcome_is_explored(&server_error));
    }

    #[test]
    fn only_classifies_rejections_during_fetch() {
        let valid: Result<(), AppError> = Ok(());
        let placeholder: Result<(), AppError> =
            Err(AppError::new(ErrorKind::NotFound, "placeholder"));
        let timeout: Result<(), AppError> = Err(AppError::new(ErrorKind::Timeout, "timeout"));

        assert!(!classify_rejection(&valid));
        assert!(classify_rejection(&placeholder));
        assert!(!classify_rejection(&timeout));
    }

    fn temp_store_directory(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let directory = std::env::temp_dir().join(format!(
            "random-frame-prntsc-{name}-{}-{nonce}",
            std::process::id()
        ));
        directory
    }

    #[test]
    fn revisits_navigation_and_restart_reloads_never_count_as_new_activity() -> Result<(), AppError>
    {
        use crate::persistence::DailyActivitySnapshot;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let directory = std::env::temp_dir().join(format!(
            "random-frame-prntsc-activity-once-{}-{nonce}",
            std::process::id()
        ));
        let day = "2026-09-22";
        let data = PersistentState::new(&directory)?;

        // First view and one unavailable id.
        record_exploration(&data, 1, ExplorationOutcome::Viewed, day)?;
        record_exploration(&data, 2, ExplorationOutcome::Rejected, day)?;
        // Uncached back/forward or history jump re-fetches; may later fail.
        record_exploration(&data, 1, ExplorationOutcome::Viewed, day)?;
        record_exploration(&data, 1, ExplorationOutcome::Rejected, day)?;
        record_exploration(&data, 2, ExplorationOutcome::Rejected, day)?;

        // Restart reloads state, then re-fetches the selected frame.
        drop(data);
        let data = PersistentState::new(&directory)?;
        let explored = &data.explored;
        let activity = &data.activity;
        record_exploration(&data, 1, ExplorationOutcome::Viewed, day)?;

        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 22).unwrap_or_default();
        assert_eq!(
            activity.recent_days(today, 1),
            vec![(
                day.to_owned(),
                DailyActivitySnapshot {
                    viewed: 1,
                    rejected: 1
                }
            )]
        );
        assert_eq!(explored.count(), 2);
        assert_eq!(explored.viewable_count(), 1);
        assert_eq!(explored.unavailable_count(), 1);
        assert_eq!(
            usize::try_from(activity.viewed_total()).ok(),
            Some(explored.viewable_count())
        );
        std::fs::remove_dir_all(directory).map_err(AppError::persistence)
    }

    fn pick_from(candidates: &[&str]) -> impl FnMut() -> String {
        let mut index = 0;
        let candidates: Vec<String> = candidates.iter().map(|value| (*value).to_owned()).collect();
        move || {
            let candidate = candidates.get(index).cloned().unwrap_or_default();
            index += 1;
            candidate
        }
    }

    #[test]
    fn skips_already_explored_candidates_before_returning_one() -> Result<(), AppError> {
        let directory = temp_store_directory("skip");
        let store = ExplorationStore::new(&directory)?;
        let seen = SeenStore::new(&directory)?;
        store.mark(item_id_value("abc123")?, ExplorationOutcome::Viewed)?;
        store.mark(item_id_value("abc124")?, ExplorationOutcome::Rejected)?;
        seen.insert(item_id_value("abc125")?)?;
        store.mark(item_id_value("abc126")?, ExplorationOutcome::Rejected)?;
        seen.insert(item_id_value("abc126")?)?;

        let picked = pick_unexplored_id(
            &store,
            &seen,
            pick_from(&["abc123", "abc124", "abc125", "abc126", "abc127"]),
        )?;

        assert_eq!(picked, "abc127");
        Ok(())
    }

    #[test]
    fn returns_first_candidate_immediately_when_it_is_unexplored() -> Result<(), AppError> {
        let directory = temp_store_directory("first");
        let store = ExplorationStore::new(&directory)?;
        let seen = SeenStore::new(&directory)?;

        let picked = pick_unexplored_id(&store, &seen, pick_from(&["abc123", "abc124"]))?;

        assert_eq!(picked, "abc123");
        Ok(())
    }

    #[test]
    fn returns_typed_error_after_32_known_candidates() -> Result<(), AppError> {
        let directory = temp_store_directory("exhausted");
        let store = ExplorationStore::new(&directory)?;
        let seen = SeenStore::new(&directory)?;
        store.mark(item_id_value("abc123")?, ExplorationOutcome::Viewed)?;

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let picked = pick_unexplored_id(&store, &seen, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            "abc123".to_owned()
        });

        assert!(matches!(
            picked,
            Err(AppError {
                kind: ErrorKind::NoNewFrame,
                ..
            })
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 32);
        Ok(())
    }

    #[test]
    fn newly_seen_frame_is_rejected_after_fetch() -> Result<(), AppError> {
        let directory = temp_store_directory("race");
        let explored = ExplorationStore::new(&directory)?;
        let seen = SeenStore::new(&directory)?;
        let id = item_id_value("abc123")?;
        let frame = FetchedFrame {
            item: RandomItem {
                id: "abc123".to_owned(),
                source: "prntsc".to_owned(),
                source_page_url: "https://prnt.sc/abc123".to_owned(),
                mime_type: "image/png".to_owned(),
            },
            bytes: Arc::new(vec![1]),
        };
        seen.insert(id)?;
        assert!(matches!(
            reject_newly_known(&explored, &seen, id, Ok(frame)),
            Err(AppError {
                kind: ErrorKind::NoNewFrame,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn seen_without_local_classification_is_not_picked_again() -> Result<(), AppError> {
        let directory = temp_store_directory("remote-seen");
        let explored = ExplorationStore::new(&directory)?;
        let seen = SeenStore::new(&directory)?;
        let id = item_id_value("abc123")?;
        seen.insert(id)?;
        let picked = pick_unexplored_id(&explored, &seen, pick_from(&["abc123", "abc124"]))?;
        assert_eq!(picked, "abc124");
        Ok(())
    }
}
