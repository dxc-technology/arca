//! The log filter of the running server, and how the stored `log_level`
//! setting is applied to it.
//!
//! The setting can change through the Admin API, a configuration import, a
//! control op from a cluster peer or the anti-entropy merge. All of them end in
//! [`LogFilter::sync`], which applies whatever the store holds.

use arca_core::store::ServerConfigStore;
use tokio::sync::Mutex;

/// Key of the stored log level in `server_config`.
pub const LOG_LEVEL_KEY: &str = "log_level";

type FilterFn = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Handle to the reloadable tracing filter.
pub struct LogFilter {
    /// The filter the server started with, in force when no level is stored.
    startup: String,
    /// Where `startup` comes from, as reported by `GET /admin/settings`.
    startup_source: &'static str,
    validate: FilterFn,
    reload: FilterFn,
    /// The last filter `sync` tried to apply. Held across the store read and
    /// the reload, so concurrent syncs cannot apply an older value last.
    current: Mutex<String>,
}

impl LogFilter {
    pub fn new(
        startup: String,
        startup_source: &'static str,
        validate: FilterFn,
        reload: FilterFn,
    ) -> Self {
        Self {
            current: Mutex::new(startup.clone()),
            startup,
            startup_source,
            validate,
            reload,
        }
    }

    pub fn startup(&self) -> &str {
        &self.startup
    }

    pub fn startup_source(&self) -> &'static str {
        self.startup_source
    }

    /// Checks that `filter` is a valid filter, without applying it.
    pub fn validate(&self, filter: &str) -> Result<(), String> {
        (self.validate)(filter)
    }

    /// Applies the stored level, or the startup filter when none is stored.
    /// Does nothing when that is already the filter in force.
    pub async fn sync(&self, store: &dyn ServerConfigStore) {
        let mut current = self.current.lock().await;
        let stored = match store.get_server_config(LOG_LEVEL_KEY).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to read the stored log level, keeping the current one");
                return;
            }
        };
        let source = if stored.is_some() { "database" } else { self.startup_source };
        let level = stored.unwrap_or_else(|| self.startup.clone());
        if *current == level {
            return;
        }
        match (self.reload)(&level) {
            Ok(()) => tracing::info!(level = %level, source, "Log level applied"),
            // Only a value stored by an earlier version can be invalid.
            Err(e) => tracing::warn!(
                error = %e, level = %level, source,
                "Failed to apply the log level, keeping the current one"
            ),
        }
        // Also after a failure, so an invalid value is reported once.
        *current = level;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arca_core::error::ArcaError;
    use std::sync::{Arc, Mutex as StdMutex};

    #[derive(Default)]
    struct OneKeyStore(StdMutex<Option<String>>);

    impl OneKeyStore {
        fn put(&self, value: Option<&str>) {
            *self.0.lock().unwrap() = value.map(str::to_string);
        }
    }

    #[async_trait::async_trait]
    impl ServerConfigStore for OneKeyStore {
        async fn get_server_config(&self, key: &str) -> Result<Option<String>, ArcaError> {
            assert_eq!(key, LOG_LEVEL_KEY);
            Ok(self.0.lock().unwrap().clone())
        }
        async fn set_server_config(&self, _: &str, value: &str) -> Result<(), ArcaError> {
            self.put(Some(value));
            Ok(())
        }
        async fn delete_server_config(&self, _: &str) -> Result<bool, ArcaError> {
            Ok(self.0.lock().unwrap().take().is_some())
        }
        async fn list_server_config(&self) -> Result<Vec<(String, String)>, ArcaError> {
            Ok(Vec::new())
        }
    }

    /// A filter that started from `ARCA_LOG=warn`, recording every reload
    /// attempt and refusing `bad`.
    fn filter() -> (LogFilter, Arc<StdMutex<Vec<String>>>) {
        fn check(f: &str) -> Result<(), String> {
            if f == "bad" { Err("invalid".into()) } else { Ok(()) }
        }
        let reloads = Arc::new(StdMutex::new(Vec::new()));
        let log = reloads.clone();
        let filter = LogFilter::new(
            "warn".into(),
            "environment",
            Box::new(check),
            Box::new(move |f| {
                log.lock().unwrap().push(f.to_string());
                check(f)
            }),
        );
        (filter, reloads)
    }

    #[tokio::test]
    async fn sync_applies_the_stored_level_and_returns_to_the_startup_filter() {
        let (filter, reloads) = filter();
        let store = OneKeyStore::default();

        filter.sync(&store).await;
        assert!(reloads.lock().unwrap().is_empty(), "nothing stored, nothing to do");

        store.put(Some("debug"));
        filter.sync(&store).await;
        filter.sync(&store).await;
        store.put(None);
        filter.sync(&store).await;
        assert_eq!(*reloads.lock().unwrap(), ["debug", "warn"]);
    }

    #[tokio::test]
    async fn sync_tries_an_invalid_stored_level_once() {
        let (filter, reloads) = filter();
        let store = OneKeyStore::default();

        store.put(Some("bad"));
        filter.sync(&store).await;
        filter.sync(&store).await;
        assert_eq!(*reloads.lock().unwrap(), ["bad"]);

        store.put(Some("info"));
        filter.sync(&store).await;
        assert_eq!(*reloads.lock().unwrap(), ["bad", "info"]);
    }
}
