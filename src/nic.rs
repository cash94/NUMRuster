//! Optional resolver for the alternate tracker name supported by NUMParser.
//! Never send ordinary application domains or user-provided DNS arguments to dig.
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::lookup_host, process::Command, sync::OnceCell, time::timeout};

pub const HOST: &str = "rutor.lib";

#[derive(Default)]
pub struct NicResolver(Arc<OnceCell<Vec<SocketAddr>>>);

fn parse_reply(bytes: &[u8]) -> io::Result<Vec<SocketAddr>> {
    let mut addresses: Vec<_> = String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|s| s.trim().parse::<IpAddr>().ok())
        .map(|ip| SocketAddr::new(ip, 0))
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    if addresses.is_empty() {
        return Err(io::Error::other("no addresses for rutor.lib"));
    }
    Ok(addresses)
}

async fn alternate() -> io::Result<Vec<SocketAddr>> {
    let reply = timeout(
        Duration::from_secs(10),
        Command::new("dig")
            .args([
                "-r",
                "+time=4",
                "+tries=1",
                "+short",
                "@151.80.222.79",
                HOST,
                "A",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !reply.status.success() {
        return Err(io::Error::other("rutor.lib DNS lookup failed"));
    }
    parse_reply(&reply.stdout)
}

impl Resolve for NicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let cache = self.0.clone();
        Box::pin(async move {
            let addresses = if name
                .as_str()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(HOST)
            {
                cache
                    .get_or_try_init(|| async {
                        if let Ok(iter) = lookup_host((HOST, 0)).await {
                            let result: Vec<_> = iter.collect();
                            if !result.is_empty() {
                                return Ok(result);
                            }
                        }
                        alternate().await
                    })
                    .await?
                    .clone()
            } else {
                lookup_host((name.as_str(), 0)).await?.collect()
            };
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_returns_address_lines_and_reuses_lookup_for_one_job() {
        assert!(parse_reply(b"no data\n").is_err());
        let values = parse_reply(b"alias.test.\n192.0.2.1\n192.0.2.1\n").unwrap();
        assert_eq!(values, ["192.0.2.1:0".parse::<SocketAddr>().unwrap()]);
        let resolver = NicResolver::default();
        resolver.0.set(values.clone()).unwrap();
        let actual: Vec<_> = resolver
            .resolve(HOST.parse::<Name>().unwrap())
            .await
            .unwrap()
            .collect();
        assert_eq!(actual, values);
    }
}
