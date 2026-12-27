//! Asks Telegram which of a chat's recorded messages come back empty.

use std::collections::HashSet;

use tokio::time::{Instant, sleep};

use super::{AccessHash, ChannelCache, ChannelInfo, MessagePage, Observed, Peer, Rpc, VerifyError};

#[cfg(test)]
mod tests;

/// The most message IDs one request takes.
const BATCH_SIZE: usize = 100;
/// How often one request is retried after a FLOOD_WAIT.
const MAX_FLOOD_WAITS: u32 = 3;
/// A Bot API supergroup chat ID is `-(offset + channel ID)`.
const SUPERGROUP_OFFSET: i64 = 1_000_000_000_000;

/// Returns which of `ids` Telegram answers with an empty message.
///
/// `ids` must be distinct. Any error discards every partial result. Chats other
/// than supergroups and basic groups are never asked about.
pub(super) async fn deleted_ids(
    rpc: &dyn Rpc,
    cache: &dyn ChannelCache,
    chat_id: i64,
    chat_type: &str,
    ids: &[i32],
    deadline: Instant,
) -> Result<HashSet<i32>, VerifyError> {
    if ids.is_empty() || !matches!(chat_type, "supergroup" | "group") {
        return Ok(HashSet::new());
    }

    let id = chat_id.checked_neg().ok_or(VerifyError::InvalidPeer)?;
    let checker = Checker {
        rpc,
        cache,
        deadline,
    };
    let check = async {
        match chat_type {
            "supergroup" if id > SUPERGROUP_OFFSET => {
                checker.supergroup(id - SUPERGROUP_OFFSET, ids).await
            }
            "group" if (1..SUPERGROUP_OFFSET).contains(&id) => {
                checker.empty_ids(Chat::Basic(id), ids).await
            }
            _ => Err(VerifyError::InvalidPeer),
        }
    };

    super::within_budget(deadline, check).await
}

/// A chat to ask about, with what a request for its messages needs.
#[derive(Clone, Copy)]
enum Chat {
    Basic(i64),
    Channel(i64, AccessHash),
}

struct Checker<'a> {
    rpc: &'a dyn Rpc,
    cache: &'a dyn ChannelCache,
    deadline: Instant,
}

impl Checker<'_> {
    /// Checks a supergroup, with the cached access hash when there is one.
    ///
    /// A cached hash is resolved again, once, when Telegram rejects it and when
    /// every message comes back empty, in case lost access shows up that way.
    async fn supergroup(&self, id: i64, ids: &[i32]) -> Result<HashSet<i32>, VerifyError> {
        let cached = self.cache.get(id).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "failed to read a cached supergroup access hash");
            None
        });
        let Some(hash) = cached else {
            let hash = self.resolve(id).await?;
            return self.empty_ids(Chat::Channel(id, hash), ids).await;
        };

        let result = self.empty_ids(Chat::Channel(id, hash), ids).await;
        let rejected = result == Err(VerifyError::ChannelInvalid);
        let all_empty = matches!(&result, Ok(deleted) if deleted.len() == ids.len());
        if !rejected && !all_empty {
            return result;
        }

        let fresh = self.resolve(id).await?;
        if rejected || fresh != hash {
            return self.empty_ids(Chat::Channel(id, fresh), ids).await;
        }
        result
    }

    /// Resolves and caches the access hash of a supergroup. Bots may ask with a
    /// zero hash; a min channel carries no usable one.
    async fn resolve(&self, channel_id: i64) -> Result<AccessHash, VerifyError> {
        let channels = self
            .request(|| self.rpc.get_channels(channel_id, AccessHash(0)))
            .await?;
        // The first entry naming the channel decides, even if a later one is usable.
        let first = channels.into_iter().find(|channel| {
            matches!(
                channel,
                ChannelInfo::Channel { id, .. } | ChannelInfo::Forbidden(id) if *id == channel_id
            )
        });
        let Some(ChannelInfo::Channel {
            min: false,
            hash: Some(hash),
            ..
        }) = first
        else {
            return Err(VerifyError::Unavailable);
        };

        if let Err(error) = self.cache.put(channel_id, hash).await {
            tracing::warn!(%error, "failed to cache a supergroup access hash");
        }
        Ok(hash)
    }

    /// Asks about `ids` in batches. The first failing batch fails the whole run.
    async fn empty_ids(&self, chat: Chat, ids: &[i32]) -> Result<HashSet<i32>, VerifyError> {
        let mut deleted = HashSet::new();
        for batch in ids.chunks(BATCH_SIZE) {
            let (peer, page) = match chat {
                Chat::Basic(id) => {
                    let page = self.request(|| self.rpc.get_messages(batch)).await?;
                    (Peer::Basic(id), page)
                }
                Chat::Channel(id, hash) => {
                    let page = self
                        .request(|| self.rpc.get_channel_messages(id, hash, batch))
                        .await?;
                    (Peer::Channel(id), page)
                }
            };
            collect_empty(page, batch, peer, &mut deleted)?;
        }
        Ok(deleted)
    }

    /// Runs `call`, and again after a FLOOD_WAIT that ends before the deadline.
    async fn request<T, F>(&self, call: impl Fn() -> F) -> Result<T, VerifyError>
    where
        F: Future<Output = Result<T, VerifyError>>,
    {
        let mut flood_waits = 0;
        loop {
            super::check_deadline(self.deadline)?;
            let result = call().await;
            super::check_deadline(self.deadline)?;
            let Err(VerifyError::FloodWait(wait)) = result else {
                return result;
            };
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if flood_waits == MAX_FLOOD_WAITS || wait >= remaining {
                return result;
            }
            flood_waits += 1;
            sleep(wait).await;
        }
    }
}

/// Adds the requested IDs that `page` reports empty to `deleted`.
///
/// An empty message naming another peer, an unknown constructor and an ID
/// missing from the answer all count as present. A present message of another
/// peer means the IDs do not belong to this chat, so the check fails.
fn collect_empty(
    page: MessagePage,
    requested: &[i32],
    peer: Peer,
    deleted: &mut HashSet<i32>,
) -> Result<(), VerifyError> {
    let MessagePage::Messages(messages) = page else {
        return Ok(());
    };
    for message in messages {
        match message {
            Observed::Empty { id, peer: named }
                if requested.contains(&id) && named.is_none_or(|named| named == peer) =>
            {
                deleted.insert(id);
            }
            Observed::Message(from) | Observed::Service(from) if from != peer => {
                return Err(VerifyError::WrongPeer);
            }
            _ => {}
        }
    }
    Ok(())
}
