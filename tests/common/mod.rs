use anyhow::Result;
use futures_util::future::BoxFuture;
use numruster::http::{Reply, Request, Service, Transport};
use serde_json::Value;

/// Answers every logo request with an empty list, so handlers need not.
pub struct Fake<F>(pub F);

/// Passes logo requests to the handler as well.
#[allow(dead_code)]
pub struct FakeWithLogos<F>(pub F);

impl<F: Fn(&Request) -> Reply + Send + Sync> Transport for FakeWithLogos<F> {
    fn execute<'a>(&'a self, req: &'a Request) -> BoxFuture<'a, Result<Reply>> {
        Box::pin(async { Ok((self.0)(req)) })
    }
}

impl<F: Fn(&Request) -> Reply + Send + Sync> Transport for Fake<F> {
    fn execute<'a>(&'a self, req: &'a Request) -> BoxFuture<'a, Result<Reply>> {
        Box::pin(async {
            if req.service == Service::Tmdb && req.url.path().ends_with("/images") {
                return Ok(ok(serde_json::json!({"logos":[]})));
            }
            Ok((self.0)(req))
        })
    }
}

pub fn ok(value: Value) -> Reply {
    Reply {
        status: 200,
        body: serde_json::to_vec(&value).unwrap(),
    }
}

pub fn movie() -> Value {
    serde_json::json!({
        "id":77, "title":"Ёлки", "original_title":"Pines", "release_date":"2026-01-01",
        "genre_ids":[28,99], "vote_average":7.2, "vote_count":1234,
        "production_countries":[{"iso_3166_1":"RU"}]
    })
}
