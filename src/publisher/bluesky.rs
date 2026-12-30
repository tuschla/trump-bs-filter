use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, Result};
use atrium_api::app::bsky::feed::post::{RecordData, ReplyRefData};
use atrium_api::app::bsky::richtext::facet;
use atrium_api::com::atproto::repo::strong_ref::MainData;
use atrium_api::types::Union;
use atrium_api::types::string::{Datetime, RecordKey};
use bsky_sdk::BskyAgent;
use bsky_sdk::agent::config::Config;
use bsky_sdk::record::Record;
use chrono::TimeDelta;
use tracing::warn;

use crate::config::BlueskyConfig;

const BLUESKY_CHAR_LIMIT: usize = 300;

/// Ends every post, as a link to the original. The address itself took 69 of the
/// 300 characters, which split most posts in two, and could not be clicked.
const SOURCE: &str = "Source";

fn source_link(chunk: &str, url: &str) -> facet::Main {
    let link = facet::LinkData {
        uri: url.to_string(),
    };
    facet::MainData {
        features: vec![Union::Refs(facet::MainFeaturesItem::Link(Box::new(
            link.into(),
        )))],
        index: facet::ByteSliceData {
            byte_start: chunk.len() - SOURCE.len(),
            byte_end: chunk.len(),
        }
        .into(),
    }
    .into()
}

/// The same key for the same part of the same post, every time. After a lost
/// connection nobody knows whether Bluesky took the post; writing it again under
/// its key changes nothing, while a new record would show it twice.
///
/// It has to be a TID: 53 bits of microseconds and 10 free bits. Two posts can
/// share a second, so a hash of the source fills everything below it. A post without
/// a time counts as from 1970: the time of the attempt would differ on the next one.
fn record_key(source: &str, time: Option<&Datetime>, part: usize) -> RecordKey {
    const ALPHABET: &[u8; 32] = b"234567abcdefghijklmnopqrstuvwxyz";
    let hash = source.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3) // FNV-1a
    });
    let second = time.map_or(0, |t| t.as_ref().timestamp().max(0) as u64);
    let micros = second * 1_000_000 + hash % 1_000_000;
    let tid = (micros << 10) | (((hash >> 40) % 32) << 5) | (part as u64 % 32);
    let key = (0..13).map(|i| ALPHABET[(tid >> (60 - 5 * i)) as usize % 32] as char);
    RecordKey::new(key.collect()).expect("a TID is a valid record key")
}

/// Each part of a thread a millisecond after the one before. With equal times a
/// profile lists only the last part, so a post in two parts showed up as nothing
/// but its source line: 1173 of 1307 posts from October to December 2026.
fn part_time(time: &Datetime, part: usize) -> Datetime {
    Datetime::new(*time.as_ref() + TimeDelta::milliseconds(part as i64))
}

pub struct BlueskyPublisher {
    agent: BskyAgent,
    handle: String,
    password: String,
    max_per_run: Option<usize>,
    min_interval_secs: u64,
}

impl BlueskyPublisher {
    pub async fn new(config: &BlueskyConfig) -> Result<Self> {
        let agent_config = Config {
            endpoint: config.pds_url.clone(),
            ..Config::default()
        };
        let agent = BskyAgent::builder()
            .config(agent_config)
            .build()
            .await
            .context("failed to build Bluesky agent")?;
        agent
            .login(&config.handle, &config.password)
            .await
            .context("failed to login to Bluesky")?;
        Ok(Self {
            agent,
            handle: config.handle.clone(),
            password: config.password.clone(),
            max_per_run: config.max_per_run,
            min_interval_secs: config.min_interval_secs,
        })
    }

    /// Log in again if the agent holds no session. When a token refresh is
    /// rejected (e.g. 401 AuthMissing) the SDK drops the session for good, and
    /// every later call fails with "not logged in" until the process restarts:
    /// that stalled publishing for six days on 2026-09-28.
    async fn ensure_session(&self) -> Result<()> {
        if self.agent.get_session().await.is_none() {
            warn!("Bluesky session lost, logging in again");
            self.agent
                .login(&self.handle, &self.password)
                .await
                .context("failed to re-login to Bluesky")?;
        }
        Ok(())
    }
}

impl super::Publisher for BlueskyPublisher {
    fn platform(&self) -> &str {
        "bluesky"
    }

    fn max_per_run(&self) -> Option<usize> {
        self.max_per_run
    }

    fn min_interval_secs(&self) -> u64 {
        self.min_interval_secs
    }

    fn publish(
        &self,
        text: &str,
        source_url: Option<&str>,
        original_timestamp: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        let source_url = source_url.map(str::to_string);
        let status = match source_url {
            Some(_) => format!("{text}\n\n{SOURCE}"),
            None => text.to_string(),
        };
        let posted = original_timestamp.and_then(|ts| ts.parse::<Datetime>().ok());
        let timestamp = posted.clone().unwrap_or_else(Datetime::now);
        Box::pin(async move {
            self.ensure_session().await?;
            let chunks = super::split_into_chunks(&status, BLUESKY_CHAR_LIMIT);
            let mut root_ref: Option<(String, atrium_api::types::string::Cid)> = None;
            let mut parent_ref: Option<(String, atrium_api::types::string::Cid)> = None;

            for (i, chunk) in chunks.iter().enumerate() {
                let facets = source_url
                    .as_ref()
                    .filter(|_| i + 1 == chunks.len())
                    .map(|url| vec![source_link(chunk, url)]);
                let reply = parent_ref.as_ref().map(|(parent_uri, parent_cid)| {
                    let (root_uri, root_cid) = root_ref.as_ref().unwrap();
                    ReplyRefData {
                        root: MainData {
                            uri: root_uri.clone(),
                            cid: root_cid.clone(),
                        }
                        .into(),
                        parent: MainData {
                            uri: parent_uri.clone(),
                            cid: parent_cid.clone(),
                        }
                        .into(),
                    }
                    .into()
                });

                // If this fails halfway through a thread, the next cycle writes all of
                // it again under the same keys and so completes it.
                let source = source_url.as_deref().unwrap_or(&status);
                let key = record_key(source, posted.as_ref(), i);
                let response = RecordData {
                    created_at: part_time(&timestamp, i),
                    text: chunk.clone(),
                    embed: None,
                    entities: None,
                    facets,
                    labels: None,
                    langs: None,
                    reply,
                    tags: None,
                }
                .put(&self.agent, key)
                .await
                .context("failed to post to Bluesky")?;

                let uri = response.uri.clone();
                let cid = response.cid.clone();

                if root_ref.is_none() {
                    root_ref = Some((uri.clone(), cid.clone()));
                }
                parent_ref = Some((uri, cid));
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_link_covers_the_last_word() {
        let status = format!("Um 🖤 that's all…\n\n{SOURCE}");
        let link = source_link(&status, "https://truthsocial.com/@a/1");
        assert_eq!(&status[link.index.byte_start..link.index.byte_end], SOURCE);
        assert_eq!(
            serde_json::to_value(&link).unwrap(),
            serde_json::json!({
                "index": {"byteStart": status.len() - 6, "byteEnd": status.len()},
                "features": [{
                    "$type": "app.bsky.richtext.facet#link",
                    "uri": "https://truthsocial.com/@a/1"
                }]
            })
        );
    }

    #[test]
    fn record_keys_are_stable_and_distinct() {
        let time: Datetime = "2026-12-27T17:02:25+00:00".parse().unwrap();
        let key = |url: &str, part| record_key(url, Some(&time), part).as_str().to_string();
        // Must never change: a key from before an update has to match after it.
        assert_eq!(key("https://truthsocial.com/@a/1", 0), "3n5o44rzepvl2");
        let mut keys: Vec<_> = (0..200)
            .flat_map(|n| (0..5).map(move |part| (n, part)))
            .map(|(n, part)| key(&format!("https://truthsocial.com/@a/{n}"), part))
            .collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 1000);
        // Sorts by time, like every other key
        let later: Datetime = "2026-12-27T17:02:26+00:00".parse().unwrap();
        assert!(record_key("a", Some(&later), 0).as_str() > keys.last().unwrap().as_str());
        // Without a time: valid, and still one key per post and part
        assert_ne!(record_key("a", None, 0), record_key("b", None, 0));
        assert_ne!(record_key("a", None, 0), record_key("a", None, 1));
    }

    #[test]
    fn parts_have_their_own_time() {
        let time: Datetime = "2026-12-27T17:02:25+00:00".parse().unwrap();
        let times: Vec<_> = (0..3)
            .map(|i| part_time(&time, i).as_str().to_string())
            .collect();
        assert_eq!(times[0], "2026-12-27T17:02:25.000000Z");
        assert_eq!(times[1], "2026-12-27T17:02:25.001000Z");
        assert_eq!(times[2], "2026-12-27T17:02:25.002000Z");
    }

    /// The source must end up in the last part, whole, however long the text is.
    #[test]
    fn source_is_never_split() {
        for n in 0..700 {
            let status = format!(
                "{}\n\n{SOURCE}",
                "ab ".repeat(n / 3) + &"c".repeat(n % 3 + 1)
            );
            let chunks = super::super::split_into_chunks(&status, BLUESKY_CHAR_LIMIT);
            assert!(chunks.last().unwrap().ends_with(SOURCE), "{n}");
        }
    }
}
