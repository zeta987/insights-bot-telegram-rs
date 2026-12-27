//! A single low-level sender drives the verifier. All application methods
//! enter through call(), including the first initialization and bot login.
use super::{
    AccessHash, ChannelInfo, MessagePage, Observed, Peer, Rpc, VerifyError,
    session::{Active, Connector, Disconnect},
};
use crate::redis::mtproto::{MtprotoStore, ScopedChannels};
use async_trait::async_trait;
use grammers_mtproto::{
    mtp::{DeserializeError, Encrypted},
    transport::{Error as TransportError, Full},
};
use grammers_mtsender::{InvocationError, Sender, ServerAddr, connect, connect_with_auth};
use grammers_session::SessionData;
use grammers_tl_types::{self as tl, enums, functions, types};
use std::{
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

type Socket = Sender<Full, Encrypted>;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const OPEN_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) struct Login {
    pub api_id: i32,
    pub api_hash: String,
    pub token: String,
    pub bot_id: i64,
}
impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Login([redacted])")
    }
}

/// Only the DC identifier is used to select an endpoint. Persisting the
/// socket address itself could redirect a later login through the cache.
struct StoredSession {
    dc: i32,
    key: [u8; 256],
}
impl fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoredSession([redacted])")
    }
}
impl StoredSession {
    fn encode(&self) -> Vec<u8> {
        // A fresh generation ID prevents a stale process from removing a
        // newer owner, even when both logins use the same authorization key.
        let mut data = Vec::with_capacity(277);
        data.push(1);
        data.extend_from_slice(&self.dc.to_le_bytes());
        data.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        data.extend_from_slice(&self.key);
        data
    }
    fn decode(data: &[u8]) -> Result<Self, Disconnect> {
        if data.len() != 277 || data[0] != 1 {
            return Err(Disconnect::Revoked);
        }
        let dc = i32::from_le_bytes(data[1..5].try_into().unwrap());
        if !SessionData::default().dc_options.contains_key(&dc)
            || data[21..].iter().all(|b| *b == 0)
        {
            return Err(Disconnect::Revoked);
        }
        Ok(Self {
            dc,
            key: data[21..].try_into().unwrap(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Connection(Disconnect),
    Request(VerifyError),
}

impl Fault {
    fn connection(self) -> Disconnect {
        match self {
            Self::Connection(reason) => reason,
            Self::Request(VerifyError::FloodWait(wait)) => Disconnect::FloodWait(wait),
            Self::Request(_) => Disconnect::Transient,
        }
    }
}

fn classify(error: &InvocationError) -> Fault {
    match error {
        InvocationError::Rpc(rpc)
            if rpc.code == 401
                || matches!(
                    rpc.name.as_str(),
                    "AUTH_KEY_UNREGISTERED"
                        | "AUTH_KEY_DUPLICATED"
                        | "SESSION_EXPIRED"
                        | "SESSION_REVOKED"
                ) =>
        {
            Fault::Connection(Disconnect::Revoked)
        }
        InvocationError::Transport(TransportError::BadStatus { status: 404 })
        | InvocationError::Deserialize(DeserializeError::Transport(TransportError::BadStatus {
            status: 404,
        })) => Fault::Connection(Disconnect::Revoked),
        InvocationError::Rpc(rpc) => match (rpc.code, rpc.name.as_str(), rpc.value) {
            (303, "USER_MIGRATE" | "NETWORK_MIGRATE", Some(dc @ 1..=5)) => {
                Fault::Connection(Disconnect::Migrate(dc as i32))
            }
            (_, "CHANNEL_INVALID", _) => Fault::Request(VerifyError::ChannelInvalid),
            (_, "FLOOD_WAIT" | "FLOOD_PREMIUM_WAIT", Some(seconds)) => Fault::Request(
                VerifyError::FloodWait(Duration::from_secs(u64::from(seconds))),
            ),
            _ => Fault::Request(VerifyError::Unavailable),
        },
        _ => Fault::Connection(Disconnect::Transient),
    }
}

fn check_identity(expected: i64, observed: i64, is_bot: bool) -> Result<(), Disconnect> {
    if expected > 0 && is_bot && observed == expected {
        Ok(())
    } else {
        Err(Disconnect::WrongAccount)
    }
}

async fn call<Q: tl::RemoteCall>(
    sender: &mut Socket,
    query: Q,
) -> Result<Q::Return, InvocationError> {
    sender
        .invoke(&functions::InvokeWithoutUpdates { query })
        .await
}

fn identity(login: &Login, users: &[enums::User]) -> Result<(), Disconnect> {
    match users {
        [enums::User::User(user)] => check_identity(login.bot_id, user.id, user.bot),
        _ => Err(Disconnect::Transient),
    }
}

async fn authenticate(
    sender: &mut Socket,
    login: &Login,
    restored: bool,
) -> Result<(), Disconnect> {
    let fail = |e: InvocationError| classify(&e).connection();
    let init = functions::InvokeWithLayer {
        layer: tl::LAYER,
        query: functions::InitConnection {
            api_id: login.api_id,
            device_model: "Telegram bot".to_owned(),
            system_version: std::env::consts::OS.to_owned(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            system_lang_code: "en".to_owned(),
            lang_pack: String::new(),
            lang_code: "en".to_owned(),
            proxy: None,
            params: None,
            query: functions::help::GetConfig {},
        },
    };
    call(sender, init).await.map_err(fail)?;
    let myself = || functions::users::GetUsers {
        id: vec![enums::InputUser::UserSelf],
    };
    match call(sender, myself()).await {
        Ok(users) => identity(login, &users)?,
        // An unauthenticated new key is the normal, first bot login.
        // Never reuse an explicitly revoked or duplicated key for login.
        Err(InvocationError::Rpc(error))
            if !restored && error.code == 401 && error.name == "AUTH_KEY_UNREGISTERED" =>
        {
            let result = call(
                sender,
                functions::auth::ImportBotAuthorization {
                    flags: 0,
                    api_id: login.api_id,
                    api_hash: login.api_hash.clone(),
                    bot_auth_token: login.token.clone(),
                },
            )
            .await
            .map_err(fail)?;
            let enums::auth::Authorization::Authorization(authorization) = result else {
                return Err(Disconnect::WrongAccount);
            };
            identity(login, &[authorization.user])?;
        }
        Err(error) => return Err(fail(error)),
    }
    let users = call(sender, myself()).await.map_err(fail)?;
    identity(login, &users)
}

// Keep replies bound to this specific connection. A stale caller holding an
// old handle can never send through or disconnect the current generation.
type Reply<T> = oneshot::Sender<Result<T, VerifyError>>;
enum Query {
    Channels(i64, AccessHash, Reply<Vec<ChannelInfo>>),
    Messages(Option<(i64, AccessHash)>, Vec<i32>, Reply<MessagePage>),
}
struct Handle(mpsc::Sender<Query>, Option<ScopedChannels>);

impl Handle {
    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Query) -> Result<T, VerifyError> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(make(tx))
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        rx.await.unwrap_or(Err(VerifyError::Unavailable))
    }
    async fn messages(
        &self,
        channel: Option<(i64, AccessHash)>,
        ids: &[i32],
    ) -> Result<MessagePage, VerifyError> {
        self.request(|tx| Query::Messages(channel, ids.to_vec(), tx))
            .await
    }
}

#[async_trait]
impl Rpc for Handle {
    fn channel_cache(&self) -> Option<&dyn super::ChannelCache> {
        self.1.as_ref().map(|c| c as &dyn super::ChannelCache)
    }
    async fn get_channels(
        &self,
        id: i64,
        hash: AccessHash,
    ) -> Result<Vec<ChannelInfo>, VerifyError> {
        self.request(|tx| Query::Channels(id, hash, tx)).await
    }
    async fn get_channel_messages(
        &self,
        id: i64,
        hash: AccessHash,
        ids: &[i32],
    ) -> Result<MessagePage, VerifyError> {
        self.messages(Some((id, hash)), ids).await
    }
    async fn get_messages(&self, ids: &[i32]) -> Result<MessagePage, VerifyError> {
        self.messages(None, ids).await
    }
}

fn input_channel(channel_id: i64, hash: AccessHash) -> enums::InputChannel {
    enums::InputChannel::Channel(types::InputChannel {
        channel_id,
        access_hash: hash.0,
    })
}

fn channels(response: enums::messages::Chats) -> Vec<ChannelInfo> {
    let chats = match response {
        enums::messages::Chats::Chats(r) => r.chats,
        enums::messages::Chats::Slice(r) => r.chats,
    };
    chats
        .into_iter()
        .map(|chat| match chat {
            enums::Chat::Channel(c) => ChannelInfo::Channel {
                id: c.id,
                min: c.min,
                hash: c.access_hash.map(AccessHash),
            },
            enums::Chat::ChannelForbidden(c) => ChannelInfo::Forbidden(c.id),
            _ => ChannelInfo::Other,
        })
        .collect()
}

fn peer(id: enums::Peer) -> Peer {
    match id {
        enums::Peer::User(p) => Peer::User(p.user_id),
        enums::Peer::Chat(p) => Peer::Basic(p.chat_id),
        enums::Peer::Channel(p) => Peer::Channel(p.channel_id),
    }
}

/// Only the constructor, ID and peer survive. Never log a message or
/// carry Telegram's returned text into stored history or a recap.
fn page(result: enums::messages::Messages) -> MessagePage {
    use enums::messages::Messages;
    let messages = match result {
        Messages::NotModified(_) => return MessagePage::NotModified,
        Messages::Messages(m) => m.messages,
        Messages::ChannelMessages(m) => m.messages,
        Messages::Slice(m) => m.messages,
    };
    MessagePage::Messages(
        messages
            .into_iter()
            .map(|item| match item {
                enums::Message::Empty(m) => Observed::Empty {
                    id: m.id,
                    peer: m.peer_id.map(peer),
                },
                enums::Message::Message(m) => Observed::Message(peer(m.peer_id)),
                enums::Message::Service(m) => Observed::Service(peer(m.peer_id)),
            })
            .collect(),
    )
}

fn complete<T>(reply: Reply<T>, result: Result<T, InvocationError>) -> Result<(), Disconnect> {
    let response = match result {
        Ok(value) => Ok(value),
        Err(error) => match classify(&error) {
            Fault::Connection(reason) => {
                let _ = reply.send(Err(VerifyError::Unavailable));
                return Err(reason);
            }
            Fault::Request(error) => Err(error),
        },
    };
    let _ = reply.send(response);
    Ok(())
}

async fn dispatch(sender: &mut Socket, request: Query) -> Result<(), Disconnect> {
    match request {
        Query::Channels(channel_id, hash, reply) if !reply.is_closed() => {
            let query = functions::channels::GetChannels {
                id: vec![input_channel(channel_id, hash)],
            };
            complete(reply, call(sender, query).await.map(channels))
        }
        Query::Messages(channel, ids, reply) if !reply.is_closed() => {
            let id = ids
                .into_iter()
                .map(|id| enums::InputMessage::Id(types::InputMessageId { id }))
                .collect();
            let result = if let Some((cid, hash)) = channel {
                call(
                    sender,
                    functions::channels::GetMessages {
                        channel: input_channel(cid, hash),
                        id,
                    },
                )
                .await
            } else {
                call(sender, functions::messages::GetMessages { id }).await
            };
            complete(reply, result.map(page))
        }
        _ => Ok(()),
    }
}

fn into_active(mut sender: Socket, channels: Option<ScopedChannels>) -> Active {
    let (tx, mut rx) = mpsc::channel(32);
    let driver = Box::pin(async move {
        loop {
            tokio::select! {
                command=rx.recv()=>{
                    let Some(query)=command else{return Disconnect::Transient;};
                    match timeout(COMMAND_TIMEOUT,dispatch(&mut sender,query)).await{
                        Err(_)=>return Disconnect::Transient,
                        Ok(Err(reason))=>return reason,
                        Ok(Ok(()))=>{}
                    }
                },
                event=sender.step()=>if let Err(error)=event{
                    return classify(&InvocationError::from(error)).connection();
                }
            }
        }
    });
    Active {
        rpc: Arc::new(Handle(tx, channels)),
        driver,
    }
}

/// Production connections can only use addresses shipped with the SDK.
/// No API for selecting a host from an untrusted cache value is exposed.
pub(super) struct TelegramConnector {
    pub login: Login,
    pub store: Arc<MtprotoStore>,
    /// The exact generation that this owner may replace or retire.
    current: Mutex<Option<Vec<u8>>>,
}

impl TelegramConnector {
    pub(super) fn new(login: Login, store: Arc<MtprotoStore>) -> Self {
        Self {
            login,
            store,
            current: Mutex::default(),
        }
    }

    async fn open(&self) -> Result<Active, Disconnect> {
        let previous = self
            .store
            .load_session()
            .await
            .map_err(|_| Disconnect::Transient)?;
        let expected = previous.as_ref().map(|v| v.as_bytes());
        *self.current.lock().expect("verifier generation") = expected.map(ToOwned::to_owned);
        let stored = expected.map(StoredSession::decode).transpose()?;
        let channels = self
            .store
            .pin_channels(stored.is_some())
            .await
            .map_err(|_| Disconnect::Transient)?;
        let known = SessionData::default();
        let mut dc = stored.as_ref().map_or(known.home_dc, |s| s.dc);
        let mut visited = std::collections::HashSet::new();

        while visited.insert(dc) {
            let address = known
                .dc_options
                .get(&dc)
                .map(|option| SocketAddr::V4(option.ipv4))
                .ok_or(Disconnect::Transient)?;
            let remote = ServerAddr::Tcp { address };
            let key = stored.as_ref().filter(|s| s.dc == dc);
            let mut sender = if let Some(session) = key {
                connect_with_auth(Full::new(), remote, session.key)
                    .await
                    .map_err(|_| Disconnect::Transient)?
            } else {
                connect(Full::new(), remote)
                    .await
                    .map_err(|e| classify(&e).connection())?
            };

            match authenticate(&mut sender, &self.login, key.is_some()).await {
                Ok(()) => {}
                Err(Disconnect::Migrate(destination)) => {
                    dc = destination;
                    continue;
                }
                Err(error) => return Err(error),
            }

            let session = StoredSession {
                dc,
                key: sender.auth_key(),
            }
            .encode();
            if !self
                .store
                .save_session(expected, &session)
                .await
                .map_err(|_| Disconnect::Transient)?
            {
                return Err(Disconnect::Transient);
            }
            *self.current.lock().expect("verifier generation") = Some(session);
            if !matches!(channels.is_current().await, Ok(true)) {
                return Err(Disconnect::Transient);
            }
            tracing::info!(target:"mtproto",bot_id=self.login.bot_id,"message verifier connected without subscribing to updates");
            return Ok(into_active(sender, Some(channels)));
        }
        Err(Disconnect::Transient)
    }
}

#[async_trait]
impl Connector for TelegramConnector {
    async fn connect(&self) -> Result<Active, Disconnect> {
        timeout(OPEN_TIMEOUT, self.open())
            .await
            .unwrap_or(Err(Disconnect::Transient))
    }

    async fn forget(&self, full: bool) -> Result<(), VerifyError> {
        let expected = self.current.lock().expect("verifier generation").take();
        if self.store.forget(expected.as_deref(), full).await? {
            Ok(())
        } else {
            Err(VerifyError::Unavailable)
        }
    }
}

#[cfg(test)]
mod classification_tests;
#[cfg(test)]
mod tests;
