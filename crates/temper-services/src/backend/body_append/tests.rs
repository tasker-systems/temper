use super::*;
use std::collections::HashSet;

use serde_json::json;
use temper_core::types::authorship::ActContext;
use temper_core::types::ids::ContextId;
use temper_core::types::precondition::ResourceExpect;
use temper_workflow::operations::Surface;

use crate::commands::BodyUpdate;

fn append(resource: ResourceId, key: Uuid) -> UpdateResource {
    UpdateResource {
        resource,
        title: None,
        slug: None,
        body: Some(BodyUpdate::appending("more\n", Some(key))),
        managed_meta: None,
        open_meta: None,
        open_meta_add: None,
        goal: None,
        move_to: None,
        context_ref: None,
        expect: None,
        if_match: None,
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

fn hash(cmd: &UpdateResource) -> String {
    AppendKey::of(cmd)
        .expect("hashes")
        .expect("a keyed append")
        .request_hash
}

/// FAILS IF a field the update would write is left out of what a key stands for: a second update that
/// differs only there would be answered as a repeat and silently not made.
#[test]
fn everything_the_update_writes_is_in_its_hash() {
    let resource = ResourceId::from(Uuid::now_v7());
    let key = Uuid::now_v7();
    let base = append(resource, key);
    let with = |change: &dyn Fn(&mut UpdateResource)| {
        let mut cmd = append(resource, key);
        change(&mut cmd);
        hash(&cmd)
    };
    let other = Uuid::now_v7();
    let hashes = [
        hash(&base),
        with(&|c| c.body.as_mut().unwrap().content = "else\n".to_string()),
        with(&|c| c.body.as_mut().unwrap().sources = vec![ProvenanceSource::Resource(other)]),
        with(&|c| c.title = Some("t".to_string())),
        with(&|c| c.slug = Some("t".to_string())),
        with(&|c| {
            c.managed_meta = Some(ManagedMeta {
                stage: Some("done".to_string()),
                ..Default::default()
            })
        }),
        with(&|c| c.open_meta = Some(json!({"tags": ["a"]}))),
        with(&|c| c.open_meta_add = Some(json!({"tags": ["a"]}))),
        with(&|c| c.goal = Some(GoalPatch::Set(ResourceId::from(other)))),
        with(&|c| c.goal = Some(GoalPatch::Clear)),
        with(&|c| {
            c.move_to = Some(MoveSpec {
                context_to: Some(ContextId::from(other)),
                type_to: None,
            })
        }),
        with(&|c| {
            c.move_to = Some(MoveSpec {
                context_to: None,
                type_to: Some("t".to_string()),
            })
        }),
        with(&|c| c.context_ref = Some("t".to_string())),
        // The key itself: without it, equal appends under two keys would show as equal.
        hash(&append(resource, other)),
    ];
    let distinct: HashSet<&String> = hashes.iter().collect();
    assert_eq!(distinct.len(), hashes.len(), "{hashes:#?}");
}

/// FAILS IF a retry sent with a fresher token reads as a different request.
#[test]
fn what_the_update_expects_is_not_in_its_hash() {
    let cmd = append(ResourceId::from(Uuid::now_v7()), Uuid::now_v7());
    let guarded = UpdateResource {
        expect: Some(ResourceExpect {
            body: Some("token".to_string()),
            ..Default::default()
        }),
        ..cmd.clone()
    };
    assert_eq!(hash(&cmd), hash(&guarded));
}
