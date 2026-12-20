//! The engine: one database, shared by its sessions (ADR-0031).

use std::path::Path;
use std::sync::{Arc, Mutex};

use interlaken_exec::{DEFAULT_QUERY_BUDGET, MemoryPool};
use interlaken_ir::catalog::{Catalog, InMemoryCatalog};
use interlaken_ir::security::{
    CacheStats, EntityUid, PolicyProvider, ResidualCache, RlsProvider, SecurityContext,
};
use interlaken_storage::{FjallStorage, Storage, StorageOptions, TxnOptions};

use super::connection::Session;
use crate::attribution::{Attribution, Attributor};
use crate::catalog::{CatalogCache, create_catalog_tables, schema_version};
use crate::error::EngineError;
use crate::files::ObjectStoreConfig;
use crate::policy::{
    ActivePolicies, PolicyDocument, PolicySettings, VerificationMode, create_policy_tables,
};
use crate::privileges::{Privilege, grant};

/// Settings for [`Engine::create`] and [`Engine::open`].
#[derive(Clone, Debug)]
pub struct EngineOptions {
    /// Storage settings.
    pub storage: StorageOptions,
    /// Each statement's memory budget in bytes (ADR-0027).
    pub query_budget: usize,
    /// A node-wide cap on query memory shared by all sessions, if any.
    pub node_memory_limit: Option<usize>,
    /// How many residuals the residual cache holds (ADR-0019).
    pub residual_cache_capacity: usize,
    /// The policy settings a new database starts with ([`Engine::create`] only).
    pub policy_settings: PolicySettings,
    /// What labels the `interlaken_usage_*` metrics, if anything (ADR-0039).
    pub attribution: Attribution,
    /// The most distinct attribution keys; sessions with new keys beyond
    /// it count as `other`, which bounds the metrics' series.
    pub attribution_limit: usize,
    /// The object stores this node can keep file content in, by name
    /// (ADR-0044). Credentials come from the environment, never from here.
    pub object_stores: Vec<ObjectStoreConfig>,
}

impl Default for EngineOptions {
    /// Return default storage settings, the default query budget, no node
    /// cap, a 4096-entry residual cache, analysis-sufficient policy
    /// verification with an empty application context, and no attribution.
    fn default() -> Self {
        Self {
            storage: StorageOptions::default(),
            query_budget: DEFAULT_QUERY_BUDGET,
            node_memory_limit: None,
            residual_cache_capacity: 4096,
            policy_settings: PolicySettings {
                mode: VerificationMode::AnalysisSufficient,
                app_context: "{}".into(),
            },
            attribution: Attribution::Off,
            attribution_limit: 1000,
            object_stores: Vec::new(),
        }
    }
}

/// A policy provider built for one catalog and policy set.
struct ProviderEntry {
    /// The catalog's schema version.
    schema_version: u64,
    /// The policies' version.
    policy_version: i64,
    /// The policies.
    document: PolicyDocument,
    /// The namespaces' policy sets (ADR-0042).
    scopes: Vec<crate::policy::ScopedPolicies>,
    /// The application context type the provider validated against.
    app_context: String,
    /// The provider.
    provider: Arc<dyn PolicyProvider>,
}

impl ProviderEntry {
    /// Whether this provider was built for `policies`, `scopes` and
    /// `app_context`.
    fn built_for(
        &self,
        policies: &ActivePolicies,
        scopes: &[crate::policy::ScopedPolicies],
        app_context: &str,
    ) -> bool {
        self.policy_version == policies.version
            && self.document == policies.document
            && self.scopes == scopes
            && self.app_context == app_context
    }
}

/// What one transaction reuses between its statements once DDL or a
/// policy change has made the shared caches inapplicable: the catalog it
/// last loaded and the provider built over it. A catalog, policy or
/// administrative statement, or a rollback to a savepoint, clears it.
#[derive(Default)]
pub(crate) struct TxnCache {
    /// The catalog as the transaction last loaded it.
    catalog: Mutex<Option<Arc<InMemoryCatalog>>>,
    /// The provider built over that catalog.
    provider: Mutex<Option<ProviderEntry>>,
}

impl TxnCache {
    /// Return the transaction's catalog, loading it if nothing has been
    /// kept since the cache was last cleared.
    pub(crate) async fn catalog(
        &self,
        txn: &interlaken_storage::Txn,
    ) -> Result<Arc<InMemoryCatalog>, EngineError> {
        if let Some(catalog) = self.catalog.lock().expect("txn catalog lock").as_ref() {
            return Ok(catalog.clone());
        }
        let catalog = Arc::new(crate::catalog::load_catalog(txn).await?);
        *self.catalog.lock().expect("txn catalog lock") = Some(catalog.clone());
        Ok(catalog)
    }

    /// Forget the catalog and provider: the transaction's catalog or
    /// policies may have changed.
    pub(crate) fn clear(&self) {
        *self.catalog.lock().expect("txn catalog lock") = None;
        *self.provider.lock().expect("txn provider lock") = None;
    }
}

/// What the engine's sessions share.
pub(crate) struct Inner {
    /// The storage.
    pub(crate) storage: FjallStorage,
    /// Loaded catalogs by schema version.
    pub(crate) catalogs: CatalogCache,
    /// The provider for the newest committed catalog and policies.
    providers: Mutex<Option<ProviderEntry>>,
    /// A key for each policy state seen, for the residual cache (ADR-0042).
    policy_states: Mutex<std::collections::HashMap<Vec<(String, i64)>, i64>>,
    /// Residuals by everything they depend on (ADR-0019).
    pub(crate) residuals: ResidualCache,
    /// The node-wide memory pool, if any.
    pub(crate) pool: Option<Arc<MemoryPool>>,
    /// Each statement's memory budget.
    pub(crate) query_budget: usize,
    /// Sessions' attribution keys.
    pub(crate) attributor: Attributor,
    /// The object stores file content can be kept in (ADR-0044).
    pub(crate) file_stores: Arc<crate::files::FileStores>,
    /// The cluster this engine is a member of, if any (ADR-0037).
    #[cfg(feature = "cluster")]
    pub(crate) cluster: Option<Arc<interlaken_net::Cluster>>,
}

impl Inner {
    /// Return a key for the policy state of `policies` and `scopes` over
    /// the catalog at `schema_version`, distinct for every distinct state
    /// this process has seen: the residual cache's policy version
    /// (ADR-0042). The provider is built over the catalog, which decides,
    /// for one, which types may act (ADR-0047), so a schema change misses.
    pub(crate) fn policy_key(
        &self,
        policies: &ActivePolicies,
        scopes: &[crate::policy::ScopedPolicies],
        schema_version: u64,
    ) -> i64 {
        let state: Vec<(String, i64)> = std::iter::once((String::new(), policies.version))
            .chain(scopes.iter().map(|s| (s.scope.clone(), s.version)))
            // No namespace's name starts with a NUL.
            .chain(std::iter::once((
                "\0schema".to_owned(),
                i64::try_from(schema_version).unwrap_or(i64::MAX),
            )))
            .collect();
        let mut states = self.policy_states.lock().expect("policy state lock");
        let next = -i64::try_from(states.len()).unwrap_or(i64::MAX) - 1;
        *states.entry(state).or_insert(next)
    }

    /// Return the policy provider for `policies` over `catalog`, reusing
    /// the last one built if `use_cache` and nothing it depends on changed,
    /// or else the one `local` kept if it was built over this very catalog
    /// for the same policies.
    pub(crate) fn provider(
        &self,
        catalog: &Arc<InMemoryCatalog>,
        policies: &ActivePolicies,
        scopes: &[crate::policy::ScopedPolicies],
        app_context: &str,
        use_cache: bool,
        local: &TxnCache,
    ) -> Result<Arc<dyn PolicyProvider>, EngineError> {
        let version = catalog.schema_version().get();
        if catalog.entities().is_empty() {
            // Nothing is governed, so no policy applies; a Cedar schema
            // needs at least one entity type.
            return Ok(Arc::new(RlsProvider::new(Vec::new())));
        }
        if use_cache
            && let Some(entry) = self.providers.lock().expect("provider lock").as_ref()
            && entry.schema_version == version
            && entry.built_for(policies, scopes, app_context)
        {
            return Ok(entry.provider.clone());
        }
        // In a transaction whose catalog or policies changed, the version
        // isn't committed and says nothing; the catalog the transaction
        // kept does, as it's dropped whenever either may change.
        let kept = !use_cache
            && local
                .catalog
                .lock()
                .expect("txn catalog lock")
                .as_ref()
                .is_some_and(|kept| Arc::ptr_eq(kept, catalog));
        if kept
            && let Some(entry) = local.provider.lock().expect("txn provider lock").as_ref()
            && entry.built_for(policies, scopes, app_context)
        {
            return Ok(entry.provider.clone());
        }
        let shared: Arc<dyn Catalog> = catalog.clone();
        let provider: Arc<dyn PolicyProvider> = Arc::from(crate::policy::effective(
            policies,
            scopes,
            crate::policy::Replacing::Nothing,
            shared,
            app_context,
        )?);
        if kept {
            *local.provider.lock().expect("txn provider lock") = Some(ProviderEntry {
                schema_version: version,
                policy_version: policies.version,
                document: policies.document.clone(),
                scopes: scopes.to_vec(),
                app_context: app_context.to_owned(),
                provider: provider.clone(),
            });
        }
        if use_cache {
            *self.providers.lock().expect("provider lock") = Some(ProviderEntry {
                schema_version: version,
                policy_version: policies.version,
                document: policies.document.clone(),
                scopes: scopes.to_vec(),
                app_context: app_context.to_owned(),
                provider: provider.clone(),
            });
        }
        Ok(provider)
    }
}

/// An embedded database: storage, its catalog and policies, and the caches
/// its sessions share.
///
/// Cloning is cheap; clones share everything.
#[derive(Clone)]
pub struct Engine {
    /// The shared state.
    pub(crate) inner: Arc<Inner>,
}

impl Engine {
    /// Wrap opened storage.
    fn new(storage: FjallStorage, options: &EngineOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                storage,
                catalogs: CatalogCache::default(),
                providers: Mutex::new(None),
                policy_states: Mutex::new(std::collections::HashMap::new()),
                residuals: ResidualCache::new(options.residual_cache_capacity),
                pool: options.node_memory_limit.map(MemoryPool::new),
                query_budget: options.query_budget,
                attributor: Attributor::new(options.attribution.clone(), options.attribution_limit),
                file_stores: Arc::new(crate::files::FileStores::new(&options.object_stores)),
                #[cfg(feature = "cluster")]
                cluster: None,
            }),
        }
    }

    /// Create the catalog and policy tables in `storage`, with `admin` as
    /// the first administrator, unless they exist.
    async fn create_catalog(
        storage: &FjallStorage,
        options: &EngineOptions,
        admin: &EntityUid,
    ) -> Result<bool, EngineError> {
        let txn = storage.begin(TxnOptions::default()).await?;
        if interlaken_storage::catalog::tables(&txn)
            .await?
            .iter()
            .any(|t| crate::catalog::is_engine_table(t.name()))
        {
            txn.abort();
            return Ok(false);
        }
        create_catalog_tables(&txn).await?;
        create_policy_tables(&txn, &options.policy_settings).await?;
        grant(&txn, admin, Privilege::Admin).await?;
        crate::catalog::create_namespaces_table(&txn, admin).await?;
        // So Cedar policies can name the first administrator (ADR-0042).
        crate::catalog::create_principal_type(&txn, admin.ty.as_str()).await?;
        txn.commit().await?;
        Ok(true)
    }

    /// Create a database at `path`, with `admin` as its first administrator.
    ///
    /// The database starts with no tables and an empty Cedar policy set,
    /// which denies everything.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Catalog`] if `path` already holds a database,
    /// or a storage error.
    pub async fn create(
        path: impl AsRef<Path>,
        options: EngineOptions,
        admin: &EntityUid,
    ) -> Result<Self, EngineError> {
        let storage = FjallStorage::open(path, options.storage.clone())?;
        if !Self::create_catalog(&storage, &options, admin).await? {
            return Err(EngineError::Catalog("the database already exists".into()));
        }
        Ok(Self::new(storage, &options))
    }

    /// Open the database at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::Catalog`] if `path` holds no database created
    /// by [`Engine::create`], or a storage error.
    pub async fn open(path: impl AsRef<Path>, options: EngineOptions) -> Result<Self, EngineError> {
        let storage = FjallStorage::open(path, options.storage.clone())?;
        let txn = storage
            .begin(TxnOptions {
                read_only: true,
                ..TxnOptions::default()
            })
            .await?;
        let found = schema_version(&txn).await;
        txn.abort();
        found.map_err(|_| EngineError::Catalog("no database was created here".into()))?;
        Ok(Self::new(storage, &options))
    }

    /// Open the database at `path` as a member of a replicated cluster
    /// (ADR-0037): serve other members on `config.listen`, with mutual TLS,
    /// and commit through Raft. Transactions read this replica; fresh ones
    /// see everything committed anywhere first.
    ///
    /// With `config.bootstrap`, this node forms a new cluster alone if it
    /// belongs to none. It keeps an existing single-node database's data,
    /// or, given `admin`, creates a new database with `admin` as its first
    /// administrator if there is none. Other nodes then open without
    /// `bootstrap` and are added with [`Session::add_member`] on a member.
    ///
    /// # Errors
    ///
    /// A storage or network error, or [`EngineError::Catalog`] if
    /// bootstrapping finds no database and no `admin` is given.
    #[cfg(feature = "cluster")]
    pub async fn open_cluster(
        path: impl AsRef<Path>,
        options: EngineOptions,
        config: interlaken_net::ClusterConfig,
        admin: Option<&EntityUid>,
    ) -> Result<Self, EngineError> {
        let bootstrap = config.bootstrap;
        let wait = config.replica.commit.timeout;
        let cluster = interlaken_net::Cluster::open(
            path.as_ref().to_path_buf(),
            options.storage.clone(),
            config,
        )
        .await?;
        if bootstrap {
            cluster.wait_for_leader(wait).await?;
            let txn = cluster
                .storage()
                .begin(TxnOptions::default().read_only())
                .await?;
            let exists = schema_version(&txn).await.is_ok();
            txn.abort();
            if !exists {
                let admin = admin.ok_or_else(|| {
                    EngineError::Catalog(
                        "bootstrapping a cluster without a database needs an administrator".into(),
                    )
                })?;
                Self::create_catalog(cluster.storage(), &options, admin).await?;
            }
        }
        let mut engine = Self::new(cluster.storage().clone(), &options);
        Arc::get_mut(&mut engine.inner)
            .expect("a new engine isn't shared")
            .cluster = Some(Arc::new(cluster));
        Ok(engine)
    }

    /// Return the cluster this engine is a member of, if any.
    #[cfg(feature = "cluster")]
    #[must_use]
    pub fn cluster(&self) -> Option<&interlaken_net::Cluster> {
        self.inner.cluster.as_deref()
    }

    /// Return this member's view of its cluster: role, term, leader, log
    /// indexes, members and, on the leader, each member's lag. `None` for
    /// a single-node database.
    #[cfg(feature = "cluster")]
    #[must_use]
    pub fn cluster_status(&self) -> Option<interlaken_replication::ClusterStatus> {
        self.cluster().map(interlaken_net::Cluster::status)
    }

    /// Start a session for the principal and request facts in `context`.
    ///
    /// The caller authenticates the principal; the engine trusts `context`.
    #[must_use]
    pub fn session(&self, context: SecurityContext) -> Session {
        Session::new(self.clone(), context)
    }

    /// Return the timestamp of the last commit visible on this node: on a
    /// replica, the last one applied here (ADR-0040).
    #[must_use]
    pub fn visible_ts(&self) -> crate::CommitTs {
        self.inner.storage.visible_ts()
    }

    /// Wait until the commit at `ts` is visible on this node, for at most
    /// `timeout` (ADR-0040).
    ///
    /// A client that committed on one member and continues on another
    /// passes the commit's timestamp here, or begins its next transaction
    /// with [`Freshness::AtLeast`](interlaken_storage::Freshness::AtLeast),
    /// to read its own writes. On a single node a commit is visible as soon
    /// as it returns.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::NotVisible`] (SQLSTATE `57014`) after `timeout`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(engine: &interlaken_engine::Engine, token: &str) -> Result<(), Box<dyn std::error::Error>> {
    /// let ts: interlaken_engine::CommitTs = token.parse()?;
    /// engine.wait_visible(ts, std::time::Duration::from_secs(2)).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn wait_visible(
        &self,
        ts: crate::CommitTs,
        timeout: std::time::Duration,
    ) -> Result<(), EngineError> {
        tokio::time::timeout(timeout, self.inner.storage.wait_visible(ts))
            .await
            .map_err(|_| EngineError::NotVisible(ts))
    }

    /// Follow committed changes to the tables `filter` selects, in commit
    /// order, after `from`, or after the last visible commit if `from` is
    /// `None` (ADR-0040).
    ///
    /// Each [`ChangeBatch`](crate::ChangeBatch) is one committed transaction.
    /// A program that saves each batch's `commit_ts` after handling it, and
    /// resumes from it, sees every commit at least once. To start from a
    /// consistent copy, read the tables in a read-only transaction and
    /// follow from its [`Session::snapshot_ts`](crate::Session::snapshot_ts).
    ///
    /// The feed reads below policies: it is for the embedding program's own
    /// use. How far back it can resume depends on
    /// [`StorageOptions::change_retention`](interlaken_storage::StorageOptions::change_retention).
    ///
    /// # Errors
    ///
    /// Returns SQLSTATE `42P01` if a named table doesn't exist, or a storage error.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run(engine: &interlaken_engine::Engine) -> Result<(), interlaken_engine::EngineError> {
    /// use interlaken_engine::{ChangeFilter, ChangeKind};
    ///
    /// let mut feed = engine.changes(ChangeFilter::tables(["orders"]), None).await?;
    /// while let Some(batch) = feed.next().await {
    ///     let batch = batch?;
    ///     for change in &batch.changes {
    ///         if change.kind == ChangeKind::Delete {
    ///             println!("{} {:?} deleted at {}", change.table, change.key, batch.commit_ts);
    ///         }
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn changes(
        &self,
        filter: crate::ChangeFilter,
        from: Option<crate::CommitTs>,
    ) -> Result<crate::ChangeFeed, EngineError> {
        crate::ChangeFeed::open(self.inner.storage.clone(), filter, from).await
    }

    /// Return the underlying storage.
    #[must_use]
    pub fn storage(&self) -> &FjallStorage {
        &self.inner.storage
    }

    /// Return the node-wide memory pool, if [`EngineOptions::node_memory_limit`] set one.
    ///
    /// Its [`MemoryPool::used`] and [`MemoryPool::peak`] show what running
    /// statements hold.
    #[must_use]
    pub fn memory_pool(&self) -> Option<&Arc<MemoryPool>> {
        self.inner.pool.as_ref()
    }

    /// Return the residual cache's hit, miss and uncacheable counts.
    #[must_use]
    pub fn residual_cache_stats(&self) -> CacheStats {
        self.inner.residuals.stats()
    }
}
