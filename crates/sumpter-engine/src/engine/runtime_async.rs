//! Async Admin boundary backed by runtime-owned query workers.
use super::Engine;
use crate::runtime_query::{self, *};
use crate::runtime_store::{AnalyticsFilter, RuntimePricingUpdate, RuntimeRetentionUpdate};
use serde_json::Value;

impl Engine {
    pub async fn runtime_events_page_async(
        &self,
        query: &EventPageQuery,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let mut query = query.clone();
        query.filter = self.identity_filter(&query.filter);
        let aliases = query.filter.reporting_aliases.clone();
        let value = runtime_query::asynchronous::events_page(path, query).await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_trends_async(
        &self,
        query: &TrendQuery,
    ) -> Result<Value, RuntimeQueryError> {
        self.runtime_trends_cached_async("", "", query, false, false)
            .await
    }
    pub async fn runtime_trends_cached_async(
        &self,
        range_label: &str,
        granularity_label: &str,
        query: &TrendQuery,
        rolling: bool,
        force_refresh: bool,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let mut query = query.clone();
        query.filter = self.identity_filter(&query.filter);
        let aliases = query.filter.reporting_aliases.clone();
        let value = sumpter_runtime::analytics_cache::cached_trends(
            path,
            range_label.to_owned(),
            granularity_label.to_owned(),
            query,
            rolling,
            force_refresh,
        )
        .await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_facets_async(
        &self,
        filter: &RuntimeFilter,
    ) -> Result<Value, RuntimeQueryError> {
        self.runtime_facets_cached_async("", filter, false, false)
            .await
    }
    pub async fn runtime_facets_cached_async(
        &self,
        range_label: &str,
        filter: &RuntimeFilter,
        rolling: bool,
        force_refresh: bool,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let filter = self.identity_filter(filter);
        let aliases = filter.reporting_aliases.clone();
        let value = sumpter_runtime::analytics_cache::cached_facets(
            path,
            range_label.to_owned(),
            filter,
            rolling,
            force_refresh,
        )
        .await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_error_groups_async(
        &self,
        query: &ErrorPageQuery,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let mut query = query.clone();
        query.filter = self.identity_filter(&query.filter);
        let aliases = query.filter.reporting_aliases.clone();
        let value = runtime_query::asynchronous::error_groups(path, query).await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_dimension_page_async(
        &self,
        kind: DimensionKind,
        query: &DimensionPageQuery,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let mut query = query.clone();
        query.filter = self.identity_filter(&query.filter);
        let aliases = query.filter.reporting_aliases.clone();
        let value = runtime_query::asynchronous::dimension_page(path, kind, query).await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_storage_details_async(&self) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();

        let aliases = self
            .config()
            .listener
            .client_identity
            .reporting_aliases
            .clone();
        let value = runtime_query::asynchronous::storage_details(path).await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_pricing_async(&self) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let config = self.config();
        let aliases = config.listener.client_identity.reporting_aliases.clone();
        let auto_sync_enabled = config.model_catalog.remote_metadata_enabled;
        let value = runtime_query::asynchronous::pricing(path).await?;
        let mut decorated = Self::identity_query_value_with_aliases(value, &aliases)?;
        if let Some(official) = decorated
            .get_mut("officialCatalog")
            .and_then(Value::as_object_mut)
        {
            official.insert("enabled".into(), Value::Bool(auto_sync_enabled));
        }
        Ok(decorated)
    }
    pub async fn runtime_export_estimate_async(
        &self,
        query: &ExportQuery,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let mut query = query.clone();
        query.filter = self.identity_filter(&query.filter);
        let aliases = query.filter.reporting_aliases.clone();
        let value = runtime_query::asynchronous::export_estimate(path, query).await?;
        Self::identity_query_value_with_aliases(value, &aliases)
    }
    pub async fn runtime_request_chain_async(
        &self,
        request_id: &str,
    ) -> Result<Value, RuntimeQueryError> {
        let path = self.runtime_query_path()?.to_path_buf();
        let recent = self
            .inner
            .runtime_store
            .get()
            .map(|store| store.recent_changes_for_request(request_id))
            .unwrap_or_default();
        self.identity_query_value(
            runtime_query::asynchronous::request_chain_with_recent(
                path,
                request_id.to_owned(),
                recent,
            )
            .await?,
        )
    }
    pub async fn runtime_stream_export_async<F>(
        &self,
        query: &ExportQuery,
        sink: F,
    ) -> Result<ExportManifest, RuntimeQueryError>
    where
        F: FnMut(Vec<u8>) -> Result<(), String> + Send + 'static,
    {
        runtime_query::asynchronous::stream_export(
            self.runtime_query_path()?.to_path_buf(),
            {
                let mut query = query.clone();
                query.filter = self.identity_filter(&query.filter);
                query
            },
            sink,
        )
        .await
    }
    pub async fn runtime_event_async(&self, id: &str) -> Result<Option<Value>, String> {
        if let Some(store) = self.inner.runtime_store.get() {
            return store.event_async(id.to_owned()).await.map(|change| {
                change.map(|value| {
                    let mut value = serde_json::to_value(value).unwrap_or(Value::Null);
                    sumpter_runtime::runtime_query::decorate_runtime_change_value(&mut value);
                    self.identity_query_value(value).unwrap_or(Value::Null)
                })
            });
        }
        self.runtime_event(id)
    }
    pub async fn runtime_analytics_filtered_async(
        &self,
        range: &str,
        filter: &AnalyticsFilter,
    ) -> Result<Value, String> {
        self.runtime_analytics_view_async(range, filter, false)
            .await
    }
    pub async fn runtime_analytics_view_async(
        &self,
        range: &str,
        filter: &AnalyticsFilter,
        diagnostics_only: bool,
    ) -> Result<Value, String> {
        self.runtime_analytics_view_cached_async(range, filter, diagnostics_only, false, false)
            .await
    }
    pub async fn runtime_analytics_view_cached_async(
        &self,
        range: &str,
        filter: &AnalyticsFilter,
        diagnostics_only: bool,
        rolling: bool,
        force_refresh: bool,
    ) -> Result<Value, String> {
        if let Some(store) = self.inner.runtime_store.get() {
            let filter = self.identity_filter(&filter.normalized().to_runtime_filter());
            let aliases = filter.reporting_aliases.clone();
            return sumpter_runtime::analytics_cache::cached_analytics_view(
                store.database_path().to_path_buf(),
                range.to_owned(),
                filter,
                diagnostics_only,
                rolling,
                force_refresh,
            )
            .await
            .map_err(|error| error.to_string())
            .and_then(|value| {
                Self::identity_query_value_with_aliases(value, &aliases)
                    .map_err(|error| error.to_string())
            });
        }
        self.runtime_analytics_filtered(range, filter)
    }
    pub async fn runtime_set_retention_async(
        &self,
        update: RuntimeRetentionUpdate,
    ) -> Result<Value, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run_mutation(move || engine.runtime_set_retention(update))
            .await?
    }
    pub async fn runtime_replace_pricing_async(
        &self,
        update: RuntimePricingUpdate,
    ) -> Result<Value, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run_mutation(move || {
            engine.runtime_replace_pricing(update)
        })
        .await?
    }
    pub async fn runtime_sync_official_pricing_async(&self) -> Result<Value, String> {
        match crate::official_pricing_sync::fetch_with_metadata(self.config_dir().as_ref()).await {
            Ok((source, models)) => {
                if let Some(dir) = self.config_dir() {
                    let _ = crate::official_pricing_sync::save_cached_official_pricing(
                        &dir, &source, &models,
                    );
                }
                let engine = self.clone();
                let mutation = sumpter_runtime::query_executor::run_mutation(move || {
                    engine.runtime_sync_official_pricing(
                        sumpter_runtime::OfficialPricingSyncUpdate {
                            source,
                            prices: models,
                            sync_error: None,
                        },
                    )
                })
                .await??;
                serde_json::to_value(mutation).map_err(|error| error.to_string())
            }
            Err(error) => {
                let engine = self.clone();
                let recorded_error = error.clone();
                let _ = sumpter_runtime::query_executor::run_mutation(move || {
                    engine.runtime_sync_official_pricing(
                        sumpter_runtime::OfficialPricingSyncUpdate {
                            source: String::new(),
                            prices: Vec::new(),
                            sync_error: Some(recorded_error),
                        },
                    )
                })
                .await;
                Err(error)
            }
        }
    }
    pub async fn runtime_cleanup_preview_async(&self, older_than: f64) -> Result<Value, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run(move || engine.runtime_cleanup_preview(older_than))
            .await?
    }
    pub async fn runtime_cleanup_async(&self, older_than: f64) -> Result<Value, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run_mutation(move || engine.runtime_cleanup(older_than))
            .await?
    }
    pub async fn delete_runtime_session_confirmed_async(
        &self,
        id: &str,
        confirm: bool,
    ) -> Result<Value, String> {
        let engine = self.clone();
        let id = id.to_owned();
        sumpter_runtime::query_executor::run_mutation(move || {
            engine.delete_runtime_session_confirmed(&id, confirm)
        })
        .await?
    }
    pub async fn export_runtime_session_async(&self, id: &str) -> Result<Value, String> {
        let engine = self.clone();
        let id = id.to_owned();
        sumpter_runtime::query_executor::run(move || engine.export_runtime_session(&id)).await?
    }
    pub async fn clear_project_sticky_async(&self, id: &str) -> Result<Value, String> {
        let engine = self.clone();
        let id = id.to_owned();
        sumpter_runtime::query_executor::run_mutation(move || engine.clear_project_sticky(&id))
            .await?
    }
    pub async fn clear_runtime_session_sticky_async(&self, id: &str) -> Result<Value, String> {
        let engine = self.clone();
        let id = id.to_owned();
        sumpter_runtime::query_executor::run_mutation(move || {
            engine.clear_runtime_session_sticky(&id)
        })
        .await?
    }
    pub async fn reset_runtime_async(&self) -> Result<i64, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run_mutation(move || engine.reset_runtime()).await?
    }
    pub async fn recreate_runtime_async(&self) -> Result<i64, String> {
        let engine = self.clone();

        sumpter_runtime::query_executor::run_mutation(move || engine.recreate_runtime()).await?
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn runtime_events_async(
        &self,
        before: Option<i64>,
        after: Option<i64>,
        limit: usize,
        kind: Option<&str>,
        request_id: Option<&str>,
        outcome: Option<&str>,
        from: Option<f64>,
        to: Option<f64>,
    ) -> Result<Value, String> {
        let engine = self.clone();
        let kind = kind.map(str::to_owned);
        let request_id = request_id.map(str::to_owned);
        let outcome = outcome.map(str::to_owned);
        sumpter_runtime::query_executor::run(move || {
            engine.runtime_events(
                before,
                after,
                limit,
                kind.as_deref(),
                request_id.as_deref(),
                outcome.as_deref(),
                from,
                to,
            )
        })
        .await?
    }
}
