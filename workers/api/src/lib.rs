use worker::*;

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let configured = env.var("APP_NAME").ok().map(|v| v.to_string());
    let name = catalog_core::app_name(configured.as_deref()).to_string();
    Router::with_data(name)
        .get("/health", |_, ctx| {
            Response::from_json(&serde_json::json!({ "ok": true, "name": ctx.data }))
        })
        .run(req, env)
        .await
}
