use super::*;
use crate::authz::authorize;
use crate::test_support::{context, profile};
use temper_core::types::ids::ProfileId;

/// The owner of a personal context is admitted; a stranger is refused with the missing-context
/// refusal, as is a missing context.
#[sqlx::test(migrations = "../../migrations")]
async fn the_owner_is_admitted_and_a_stranger_reads_not_found(pool: PgPool) {
    let owner = ProfileId::from(profile::insert(&pool, "share-read-owner").await);
    let stranger = ProfileId::from(profile::insert(&pool, "share-read-stranger").await);
    let ctx = context::insert_personal(&pool, *owner, "listed", "listed").await;

    let admitted = authorize::<ContextShareReadAuthority>(&pool, Principal::Bare(owner), ctx)
        .await
        .expect("the owner may list");
    assert_eq!(admitted.authority(), ContextShareReadAuthority::Administers);

    for (who, caller, subject) in [
        ("stranger", stranger, ctx),
        ("missing", owner, Uuid::now_v7()),
    ] {
        match authorize::<ContextShareReadAuthority>(&pool, Principal::Bare(caller), subject).await
        {
            Err(ApiError::NotFound(message)) => assert_eq!(message, CONTEXT_REFUSAL, "{who}"),
            other => panic!("{who}: expected the missing-context refusal, got {other:?}"),
        }
    }
}
