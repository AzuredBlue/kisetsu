use super::{checked, ok, poke, success};
use crate::{
    app::Call,
    check::{Problems, Reader},
    error::{ApiError, ApiResult},
};
use kisetsu_services::profiles;
use serde_json::json;

pub(super) fn list(call: &mut Call<'_, '_>) -> ApiResult {
    let profiles = call.runtime().engine.read(|ctx| profiles::list(ctx))?;
    ok(&json!(profiles))
}

pub(super) fn save(call: &mut Call<'_, '_>) -> ApiResult {
    let mut problems = Problems::default();
    let body = call.object(&mut problems);
    checked(problems)?;
    let profile = serde_json::from_value(body.unwrap_or_default())
        .map_err(|_| ApiError::Invalid("Invalid profile settings.".into()))?;
    let id = call
        .runtime()
        .engine
        .call(move |ctx| profiles::save(ctx, profile))?;
    poke(call, "grab");
    ok(&json!({"id":id}))
}

pub(super) fn delete(call: &mut Call<'_, '_>) -> ApiResult {
    let mut problems = Problems::default();
    let id = Reader::new(&mut problems, "path")
        .path_integer("profile_id", &call.params[0])
        .unwrap_or_default();
    checked(problems)?;
    call.runtime()
        .engine
        .call(move |ctx| profiles::delete(ctx, id))?;
    success()
}
