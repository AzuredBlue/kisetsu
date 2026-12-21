use super::{checked, ok, poke, success};
use crate::{
    app::Call,
    check::{Problems, Reader},
    error::{ApiError, ApiResult},
};
use kisetsu_services::profiles;
use serde_json::json;

pub(super) fn list(call: &mut Call<'_, '_>) -> ApiResult {
    let profiles = call.runtime().engine.read(|ctx| {
        let default = profiles::default_id(ctx)?;
        let counts = ctx
            .conn
            .prepare("SELECT profile_id,count(*) FROM show_profiles GROUP BY profile_id")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
        let mut rows = Vec::new();
        for p in profiles::list(ctx)? {
            let count = counts.get(&p.id).copied().unwrap_or_default();
            let mut row = json!(p);
            row["is_default"] = json!(p.id == default);
            row["show_count"] = json!(count);
            rows.push(row);
        }
        Ok(rows)
    })?;
    ok(&json!(profiles))
}

fn draft(call: &mut Call<'_, '_>) -> Result<profiles::Profile, ApiError> {
    let mut problems = Problems::default();
    let body = call.object(&mut problems);
    checked(problems)?;
    serde_json::from_value(body.unwrap_or_default())
        .map_err(|_| ApiError::Invalid("Invalid profile settings.".into()))
}

pub(super) fn preview(call: &mut Call<'_, '_>) -> ApiResult {
    let profile = draft(call)?;
    let mut problems = Problems::default();
    let coverage = Reader::new(&mut problems, "query").query_flag(&call.query(), "coverage");
    checked(problems)?;
    let snapshot = call
        .runtime()
        .engine
        .read(|ctx| profiles::preview(ctx, &profile))?;
    if coverage {
        ok(&json!(snapshot))
    } else {
        ok(&json!(snapshot.rows))
    }
}

pub(super) fn save(call: &mut Call<'_, '_>) -> ApiResult {
    let profile = draft(call)?;
    let id = call
        .runtime()
        .engine
        .call(move |ctx| profiles::save(ctx, profile))?;
    poke(call, "grab");
    ok(&json!({"id":id}))
}

pub(super) fn delete(call: &mut Call<'_, '_>) -> ApiResult {
    let id = target(call)?;
    call.runtime()
        .engine
        .call(move |ctx| profiles::delete(ctx, id))?;
    success()
}

fn target(call: &mut Call<'_, '_>) -> Result<i64, ApiError> {
    let mut problems = Problems::default();
    let id = Reader::new(&mut problems, "path")
        .path_integer("profile_id", &call.params[0])
        .unwrap_or_default();
    checked(problems)?;
    Ok(id)
}
pub(super) fn set_default(call: &mut Call<'_, '_>) -> ApiResult {
    let id = target(call)?;
    call.runtime()
        .engine
        .call(move |ctx| profiles::set_default(ctx, id))?;
    success()
}
pub(super) fn apply_all(call: &mut Call<'_, '_>) -> ApiResult {
    let id = target(call)?;
    let (changed, skipped) = call
        .runtime()
        .engine
        .call(move |ctx| profiles::apply_all(ctx, id))?;
    poke(call, "grab");
    ok(&json!({"changed":changed,"skipped":skipped}))
}
