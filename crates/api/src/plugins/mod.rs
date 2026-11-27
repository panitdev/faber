//! The plugins this server hosts, and the per-session state the core keeps
//! for them.
//!
//! Every plugin here is a built-in: Rust implementing `faber:plugin@1.0.0`
//! natively ([`plugin::Plugin`]). Environments is bound to new projects by
//! default, and so is web search when the server has an engine.

pub mod daemon;
pub mod discord;
pub mod environments;
pub mod events;
pub mod web;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin::{Notices, Registry};
use uuid::Uuid;

use crate::agent::AgentRegistry;
use crate::db::DbPool;

/// The core prompt: the first part of every project session's system head,
/// before each binding's own `system`.
pub const CORE_PROMPT: &str = "You are Panit, an agent that does work for the user through tools. Act with tools when a call answers the question; be direct and concise, and report what you did.";

/// The system head a session starts from: the core prompt, then how the
/// people in it are shown.
pub fn core_prompt() -> String {
    format!("{CORE_PROMPT}\n\n{}", crate::said::PROMPT)
}

pub struct Plugins {
    pub registry: Arc<Registry>,
    /// Each session's notice queue. In-process, like the run registry: a
    /// notice reaches the next run on the instance that holds it.
    notices: Mutex<HashMap<Uuid, Arc<Notices>>>,
    environments: Arc<environments::places::Places>,
    plugin: Arc<environments::Environments>,
    mounts: Arc<environments::mounts::SessionMounts>,
    db: DbPool,
    /// Every binding's private store, for daemons and tool handlers alike.
    pub stores: daemon::storage::Stores,
    /// The session calls bindings make, and `key_of` / `store_of` for their
    /// tool handlers.
    pub daemon_sessions: Arc<daemon::sessions::Sessions>,
    /// Runs the daemons of plugins that have one, per bound version.
    pub daemons: Arc<daemon::supervisor::Supervisor>,
    /// Tells bindings with the `events` capability their sessions' events.
    pub events: Arc<events::Listeners>,
    /// The apps' tools, and the calls of them waiting for an app's result.
    pub integration: Arc<crate::remote_tools::Integration>,
    /// The host side of `faber:environments/mounts`, for a built-in that
    /// imports it: such a plugin takes it at construction and names
    /// [`environments::MOUNTS`] among its imports.
    // No built-in mounts yet; this is where one gets its host.
    #[allow(dead_code)]
    pub mounts_host: Arc<dyn plugin::environments::Mounts>,
}

impl Plugins {
    pub fn new(
        db: DbPool,
        agents: Arc<AgentRegistry>,
        scratch: &crate::config::ScratchSettings,
        storage: daemon::storage::Limits,
        ceilings: daemon::sessions::Ceilings,
        inbox: Arc<crate::inbox::Inbox>,
        search: Option<Arc<dyn search::SearchEngine>>,
        streams: Arc<crate::external_stream::ExternalStreams>,
        tool_timeouts: crate::integration::ToolTimeouts,
    ) -> Self {
        Plugins::with_scratch(
            db,
            agents,
            Arc::new(environments::runtime::Sandboxed::new(scratch)),
            storage,
            ceilings,
            inbox,
            search,
            streams,
            tool_timeouts,
        )
    }

    pub fn with_scratch(
        db: DbPool,
        agents: Arc<AgentRegistry>,
        scratch: Arc<dyn environments::runtime::ScratchRuntime>,
        storage: daemon::storage::Limits,
        ceilings: daemon::sessions::Ceilings,
        inbox: Arc<crate::inbox::Inbox>,
        search: Option<Arc<dyn search::SearchEngine>>,
        streams: Arc<crate::external_stream::ExternalStreams>,
        tool_timeouts: crate::integration::ToolTimeouts,
    ) -> Self {
        let places = Arc::new(environments::places::Places::new(
            db.clone(),
            agents,
            scratch,
        ));
        let mounts = Arc::new(environments::mounts::SessionMounts::new(
            db.clone(),
            Arc::clone(&places),
        ));
        let mounts_host: Arc<dyn plugin::environments::Mounts> =
            Arc::new(environments::mounts::MountsHost::new(
                Arc::clone(mounts.service()),
                Arc::clone(&mounts) as Arc<dyn environments::mounts::MountsContext>,
            ));

        let plugin = Arc::new(environments::Environments::new(
            db.clone(),
            Arc::clone(&places),
            Arc::clone(&mounts),
        ));
        let stores = daemon::storage::Stores::new(db.clone(), storage);
        let daemon_sessions = Arc::new(daemon::sessions::Sessions::new(
            db.clone(),
            stores.clone(),
            inbox,
            ceilings,
        ));

        let mut registry = Registry::new();
        registry
            .register(Arc::clone(&plugin) as Arc<dyn plugin::Plugin>, true)
            .expect("the environments plugin's manifest is valid");
        if let Some(engine) = search {
            registry
                .register(Arc::new(web::Web::new(engine)), true)
                .expect("the web plugin's manifest is valid");
        }
        // Not bound by default: it needs a bot token and a channel.
        let discord_sockets = daemon::websocket::PluginSockets::new(
            Some(discord::websocket_capability()),
            daemon::websocket::Limits::default(),
        );
        registry
            .register(
                Arc::new(discord::Discord::new(
                    Arc::clone(&discord_sockets) as Arc<dyn plugin::daemon::Websocket>,
                    Arc::clone(&daemon_sessions) as Arc<dyn plugin::daemon::DaemonHost>,
                )),
                false,
            )
            .expect("the discord plugin's manifest is valid");

        // Every app's binding in its managed project, whatever app it is.
        let integration = Arc::new(crate::remote_tools::Integration::new(
            streams,
            Arc::new(crate::remote_tools::InDb(db.clone())),
            tool_timeouts,
        ));
        registry
            .register_family(Arc::clone(&integration) as Arc<dyn plugin::Plugin>)
            .expect("the integration plugin's manifest is valid");

        let registry = Arc::new(registry);
        let daemons = Arc::new(daemon::supervisor::Supervisor::new(
            Arc::clone(&registry),
            Arc::new(Arc::clone(&daemon_sessions)),
            daemon::supervisor::Limits::default(),
        ));
        daemons.sockets(discord::ID, discord_sockets);

        Plugins {
            registry,
            notices: Mutex::new(HashMap::new()),
            environments: places,
            plugin,
            mounts,
            stores,
            daemon_sessions,
            daemons,
            events: events::Listeners::new(db.clone(), events::Limits::default()),
            integration,
            db,
            mounts_host,
        }
    }

    /// A session's notice queue, made on first use.
    pub fn notices(&self, session: Uuid) -> Arc<Notices> {
        Arc::clone(
            self.notices
                .lock()
                .expect("notice registry poisoned")
                .entry(session)
                .or_default(),
        )
    }

    /// A session's notice queue, only when this process already keeps one.
    pub fn existing_notices(&self, session: Uuid) -> Option<Arc<Notices>> {
        self.notices
            .lock()
            .expect("notice registry poisoned")
            .get(&session)
            .cloned()
    }

    /// Hands the environments plugin the state user environments are bound
    /// with. Called once, right after that state is built.
    pub fn attach(&self, state: crate::state::AppState) {
        state
            .inbox
            .attach(Arc::new(crate::inbox::StateLauncher(state.clone())));
        // Messages an earlier process accepted and never ran. Only now: runs
        // need the state that was just attached.
        let inbox = Arc::clone(&state.inbox);
        tokio::spawn(async move { inbox.recover().await });
        // Agent runs an earlier process never finished end, and say so.
        tokio::spawn(crate::run::recover_lost_children(
            state.db.clone(),
            Arc::clone(&state.inbox),
            Arc::clone(&state.agent_stops),
        ));
        self.environments.attach(state.clone());
        // Daemons start once sessions can run: their first `send` may start one.
        tokio::spawn(async move { state.plugins.refresh_daemons().await });
    }

    /// Brings the daemons in line with the enabled bindings in the database.
    /// Called at startup and after every change to a binding or project.
    pub async fn refresh_daemons(&self) {
        match daemon::desired(&self.db, &self.registry).await {
            Ok(desired) => self.daemons.reconcile(desired).await,
            Err(error) => tracing::warn!(%error, "plugin daemons not refreshed"),
        }
    }

    /// Archives and stops sandboxes an earlier process of this server left
    /// running, and deletes the scratches of sessions that are gone — a
    /// process that died between deleting a session and its scratch leaves
    /// one behind. Called once at startup, before any request is served.
    pub async fn recover(&self) {
        let scratch = self.environments.scratch();
        scratch.recover().await;
        let stored: Vec<Uuid> = scratch
            .stored_sessions()
            .await
            .iter()
            .filter_map(|id| id.parse().ok())
            .collect();
        if stored.is_empty() {
            return;
        }
        let live: Vec<Uuid> = match self.db.get().await {
            Ok(mut conn) => {
                use diesel::{ExpressionMethods, QueryDsl};
                use diesel_async::RunQueryDsl;
                match crate::schema::session::table
                    .filter(crate::schema::session::id.eq_any(&stored))
                    .select(crate::schema::session::id)
                    .load(&mut conn)
                    .await
                {
                    Ok(live) => live,
                    Err(error) => {
                        tracing::warn!(%error, "scratches of deleted sessions not swept");
                        return;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "scratches of deleted sessions not swept");
                return;
            }
        };
        for session in stored.into_iter().filter(|id| !live.contains(id)) {
            tracing::info!(%session, "deleting the scratch of a deleted session");
            scratch.delete(&session.to_string()).await;
        }
    }

    /// Deletes a session's scratch. Its mount declarations go with the
    /// session row, by cascade.
    pub async fn session_deleted(&self, session: Uuid) {
        self.plugin.forget(&session.to_string()).await;
        self.environments
            .scratch()
            .delete(&session.to_string())
            .await;
        self.notices
            .lock()
            .expect("notice registry poisoned")
            .remove(&session);
    }

    /// A plugin was removed from a project, and `lost` is what
    /// [`environments::mounts::drop_plugin`] dropped in that transaction:
    /// each session serves what is left and is told.
    pub async fn plugin_removed(&self, lost: Vec<(Uuid, Vec<String>)>) {
        self.mounts.plugin_removed(lost).await;
    }

    /// A plugin of `project` was turned on or off: its mounts stay declared
    /// and are served only while it is on.
    pub async fn plugin_toggled(&self, project: Uuid) {
        self.mounts.plugin_toggled(project).await;
    }

    /// Asks the scratch runtime to stop what has been idle past its timeout,
    /// every minute, for the life of the process.
    pub fn spawn_reaper(self: &Arc<Self>) {
        let places = Arc::clone(&self.environments);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(60));
            loop {
                every.tick().await;
                // One bad pass must not end reaping for the life of the process.
                let pass = std::panic::AssertUnwindSafe(places.scratch().reap_idle());
                if futures::FutureExt::catch_unwind(pass).await.is_err() {
                    tracing::error!("a scratch reaping pass panicked; trying again next minute");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use environment::ProcId;

    use super::environments::places::Unavailable;
    use super::environments::runtime::{Call, LiveMount, Routed, ScratchKey, ScratchRuntime};
    use super::*;

    /// A runtime that only remembers which scratches it holds and which it
    /// was told to delete.
    struct Stored {
        stored: Vec<String>,
        deleted: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ScratchRuntime for Stored {
        fn unavailable(&self) -> Option<String> {
            None
        }

        async fn route(&self, _: &ScratchKey, _: Call) -> Result<Routed, Unavailable> {
            Err(Unavailable::Internal("not for routing".to_owned()))
        }

        async fn open_sessions(&self) -> Vec<String> {
            Vec::new()
        }

        async fn stored_sessions(&self) -> Vec<String> {
            self.stored.clone()
        }

        async fn manage(&self, _: &ScratchKey, _: &[ProcId]) {}

        async fn set_mounts(&self, _: &str, _: Vec<LiveMount>) {}

        async fn recover(&self) {}

        async fn reap_idle(&self) {}

        async fn delete(&self, session: &str) {
            self.deleted.lock().unwrap().push(session.to_owned());
        }
    }

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn startup_deletes_the_scratch_of_a_session_that_is_gone() {
        use diesel_async::RunQueryDsl;

        let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL (see .env)");
        let db = crate::db::init_pool(&url).await;
        // A live session, and a scratch whose session row is gone.
        let mut conn = db.get().await.unwrap();
        let user = Uuid::now_v7();
        diesel::sql_query("INSERT INTO users (id, identity_id) VALUES ($1, $2)")
            .bind::<diesel::sql_types::Uuid, _>(user)
            .bind::<diesel::sql_types::Uuid, _>(Uuid::now_v7())
            .execute(&mut conn)
            .await
            .unwrap();
        let workspace = crate::access::personal_workspace(&mut conn, user)
            .await
            .unwrap();
        let live = Uuid::now_v7();
        diesel::insert_into(crate::schema::session::table)
            .values(crate::models::session::NewSession {
                id: live,
                workspace_id: workspace.id,
                title: None,
                created_at: crate::models::now_epoch(),
                project_id: None,
            })
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        let gone = Uuid::now_v7();
        let scratch = Arc::new(Stored {
            stored: vec![live.to_string(), gone.to_string()],
            deleted: Mutex::default(),
        });

        let plugins = Plugins::with_scratch(
            db.clone(),
            Arc::default(),
            scratch.clone(),
            daemon::storage::Limits::default(),
            daemon::sessions::Ceilings::default(),
            Arc::new(crate::inbox::Inbox::new(db.clone())),
            None,
            crate::external_stream::ExternalStreams::new(db.clone(), Default::default()),
            Default::default(),
        );
        plugins.recover().await;
        assert_eq!(
            *scratch.deleted.lock().unwrap(),
            [gone.to_string()],
            "only the scratch whose session is gone is deleted"
        );

        let mut conn = db.get().await.unwrap();
        for statement in [
            "DELETE FROM session WHERE id = $1",
            "DELETE FROM users WHERE id = $2",
        ] {
            diesel::sql_query(statement)
                .bind::<diesel::sql_types::Uuid, _>(live)
                .bind::<diesel::sql_types::Uuid, _>(user)
                .execute(&mut conn)
                .await
                .unwrap();
        }
    }
}
