use axum::{Json, Router, extract::State, routing::get};
use diesel::{ExpressionMethods, JoinOnDsl, QueryDsl, SelectableHelper};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    auth::AuthUser,
    error::{ApiResult, AppError},
    models::workspace::Workspace,
    schema::{workspace, workspace_member},
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new().route("/api/workspaces", get(list))
}

#[derive(Serialize)]
struct WorkspaceResponse {
    id: Uuid,
    kind: String,
    /// Set only for a personal workspace; `common` workspaces have no owner.
    user_id: Option<Uuid>,
    created_at: i64,
}

fn workspace_response(w: &Workspace) -> WorkspaceResponse {
    WorkspaceResponse {
        id: w.id,
        kind: w.kind.clone(),
        user_id: w.user_id,
        created_at: w.created_at,
    }
}

/// Every workspace the caller is a member of. The personal one always appears — the
/// `users_create_workspace` trigger provisions it on first login.
async fn list(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<Vec<WorkspaceResponse>>> {
    let mut conn = state.db.get().await?;
    let rows = member_of(&mut conn, user.id).await?;
    Ok(Json(rows.iter().map(workspace_response).collect()))
}

/// The workspaces `user_id` is a member of, oldest first. A managed project's
/// workspace has no members, so it is never among them.
async fn member_of(conn: &mut AsyncPgConnection, user_id: Uuid) -> ApiResult<Vec<Workspace>> {
    workspace::table
        .inner_join(workspace_member::table.on(workspace_member::workspace_id.eq(workspace::id)))
        .filter(workspace_member::user_id.eq(user_id))
        .order(workspace::created_at.asc())
        .select(Workspace::as_select())
        .load(conn)
        .await
        .map_err(|err| AppError::db(err, "workspaces.list"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{self, tests as fixture};

    #[tokio::test]
    #[ignore = "needs the database: set DATABASE_URL"]
    async fn a_managed_workspace_is_not_listed() {
        let pool = fixture::pool().await;
        let mut conn = pool.get().await.unwrap();
        let owner = fixture::user(&mut conn).await;
        let managed = managed::get_or_create(&mut conn, owner, "app_one")
            .await
            .unwrap();

        let listed = member_of(&mut conn, owner).await.unwrap();
        let personal = crate::access::personal_workspace(&mut conn, owner)
            .await
            .unwrap();
        let ids: Vec<Uuid> = listed.iter().map(|found| found.id).collect();
        assert_eq!(ids, [personal.id]);
        assert!(!ids.contains(&managed.workspace_id));

        fixture::forget(&mut conn, &[owner]).await;
    }
}
