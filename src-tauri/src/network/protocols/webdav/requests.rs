use super::WebdavBrowseResult;
use crate::store::network_connection_store::NetworkConnectionRecord;
use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use std::sync::{Arc, Mutex, OnceLock, Weak};

const MAX_IN_FLIGHT_REQUESTS: usize = 64;

type DirectoryFuture = BoxFuture<'static, Result<WebdavBrowseResult, String>>;

struct DirectoryQuery {
    connection: NetworkConnectionRecord,
    path: String,
    proxy_key: Option<String>,
}

impl DirectoryQuery {
    fn matches(
        &self,
        connection: &NetworkConnectionRecord,
        path: &str,
        proxy_key: Option<&str>,
    ) -> bool {
        self.connection.id == connection.id
            && self.connection.base_url == connection.base_url
            && self.connection.username == connection.username
            && self.connection.password == connection.password
            && self.connection.tls_certificate_der == connection.tls_certificate_der
            && self.path == path
            && self.proxy_key.as_deref() == proxy_key
    }
}

struct InFlightRequest {
    query: Weak<DirectoryQuery>,
    future: WeakShared<DirectoryFuture>,
}

#[derive(Default)]
struct DirectoryRequests {
    in_flight: Vec<InFlightRequest>,
}

impl DirectoryRequests {
    fn find_or_start(
        &mut self,
        connection: &NetworkConnectionRecord,
        path: &str,
        proxy_key: Option<&str>,
        start: impl FnOnce(Arc<DirectoryQuery>) -> DirectoryFuture,
    ) -> Option<Shared<DirectoryFuture>> {
        // Only the running future owns the query. The index holds no credentials or results.
        self.in_flight.retain(|entry| entry.query.strong_count() > 0);
        for entry in &self.in_flight {
            let Some(query) = entry.query.upgrade() else {
                continue;
            };
            if !query.matches(connection, path, proxy_key) {
                continue;
            }
            if let Some(future) = entry.future.upgrade().filter(|future| future.peek().is_none()) {
                return Some(future);
            }
        }
        if self.in_flight.len() >= MAX_IN_FLIGHT_REQUESTS {
            return None;
        }

        let query = Arc::new(DirectoryQuery {
            connection: connection.clone(),
            path: path.to_owned(),
            proxy_key: proxy_key.map(str::to_owned),
        });
        let future = start(Arc::clone(&query)).shared();
        self.in_flight.push(InFlightRequest {
            query: Arc::downgrade(&query),
            future: future
                .downgrade()
                .expect("new directory future has not been polled"),
        });
        Some(future)
    }
}

static DIRECTORY_REQUESTS: OnceLock<Mutex<DirectoryRequests>> = OnceLock::new();

pub(super) async fn share_directory_request(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    path: String,
    proxy_key: Option<String>,
) -> Result<WebdavBrowseResult, String> {
    let shared = DIRECTORY_REQUESTS
        .get_or_init(Mutex::default)
        .lock()
        .ok()
        .and_then(|mut requests| {
            requests.find_or_start(connection, &path, proxy_key.as_deref(), |query| {
                let app = app.clone();
                async move {
                    super::request_directory(
                        &app,
                        &query.connection,
                        &query.path,
                        query.proxy_key.as_deref(),
                    )
                    .await
                }
                .boxed()
            })
        });
    match shared {
        Some(future) => future.await,
        None => super::request_directory(app, connection, &path, proxy_key.as_deref()).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> NetworkConnectionRecord {
        NetworkConnectionRecord {
            id: "webdav-1".into(),
            label: "WebDAV".into(),
            protocol: "webdav".into(),
            base_url: "https://example.test/dav".into(),
            username: "user".into(),
            password: "password".into(),
            smb_use_explicit_credentials: None,
            default_path: "/".into(),
            tls_certificate_der: None,
            added_order: None,
        }
    }

    fn pending_request(query: Arc<DirectoryQuery>) -> DirectoryFuture {
        async move {
            std::future::pending::<()>().await;
            Err(query.path.clone())
        }
        .boxed()
    }

    #[tokio::test]
    async fn coalesces_waiters_without_caching_the_result() {
        let mut requests = DirectoryRequests::default();
        let connection = connection();
        let first = requests
            .find_or_start(&connection, "/Movies", None, |query| {
                async move {
                    Ok(WebdavBrowseResult {
                        path: query.path.clone(),
                        entries: Vec::new(),
                    })
                }
                .boxed()
            })
            .unwrap();
        let joined = requests
            .find_or_start(&connection, "/Movies", None, |_| {
                panic!("a matching request must join the running future");
            })
            .unwrap();

        assert_eq!(first.await.ok().unwrap().path, "/Movies");
        let next = requests
            .find_or_start(&connection, "/Movies", None, pending_request)
            .unwrap();
        assert_eq!(requests.in_flight.len(), 1);
        assert_eq!(joined.await.ok().unwrap().path, "/Movies");
        drop(next);
    }

    #[test]
    fn keeps_different_credentials_proxy_and_path_separate() {
        let mut requests = DirectoryRequests::default();
        let connection = connection();
        let mut other_connection = connection.clone();
        other_connection.password = "other".into();
        let queries = [
            (&connection, "/Movies", None),
            (&other_connection, "/Movies", None),
            (&connection, "/Movies", Some("http://proxy.test/")),
            (&connection, "/TV", None),
        ];
        let waiters = queries.map(|(connection, path, proxy)| {
            requests
                .find_or_start(connection, path, proxy, pending_request)
                .unwrap()
        });
        assert_eq!(requests.in_flight.len(), waiters.len());
    }

    #[test]
    fn bounds_the_index_and_releases_cancelled_queries() {
        let mut requests = DirectoryRequests::default();
        let connection = connection();
        let mut waiters = (0..MAX_IN_FLIGHT_REQUESTS)
            .map(|index| {
                requests
                    .find_or_start(&connection, &format!("/{index}"), None, pending_request)
                    .unwrap()
            })
            .collect::<Vec<_>>();

        assert!(requests
            .find_or_start(&connection, "/overflow", None, pending_request)
            .is_none());
        let removed = requests.in_flight.last().unwrap();
        drop(waiters.pop());
        assert!(removed.query.upgrade().is_none());
        assert!(removed.future.upgrade().is_none());
        assert!(requests
            .find_or_start(&connection, "/overflow", None, pending_request)
            .is_some());
        assert_eq!(requests.in_flight.len(), MAX_IN_FLIGHT_REQUESTS);
    }
}
