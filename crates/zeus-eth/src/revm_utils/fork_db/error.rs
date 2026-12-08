use futures::channel::mpsc::{SendError, TrySendError};
use revm::database_interface::DBErrorMarker;
use std::fmt;
use std::sync::{Arc, mpsc::RecvError};

#[allow(dead_code)]
// Errors that can happen when working with [`revm::Database`]
#[derive(Debug)]
#[non_exhaustive]
pub enum DatabaseError {
   MissingAccount(revm::primitives::Address),
   MissingCode(revm::primitives::B256),
   Recv(RecvError),
   Send(SendError),
   Message(String),
   GetAccount(revm::primitives::Address, Arc<anyhow::Error>),
   GetStorage(
      revm::primitives::Address,
      revm::primitives::U256,
      Arc<anyhow::Error>,
   ),
   GetBlockHash(revm::primitives::U256, Arc<anyhow::Error>),
   BackendFetchRequestError,
   ChannelRecvError,
}

impl fmt::Display for DatabaseError {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
         DatabaseError::MissingAccount(address) => {
            write!(f, "Failed to fetch AccountInfo {address:?}")
         }
         DatabaseError::MissingCode(code_hash) => {
            write!(f, "Could should already be loaded: {code_hash:?}")
         }
         // `transparent`: the inner error's own Display, nothing added.
         DatabaseError::Recv(err) => err.fmt(f),
         DatabaseError::Send(err) => err.fmt(f),
         DatabaseError::Message(msg) => f.write_str(msg),
         DatabaseError::GetAccount(address, cause) => {
            write!(
               f,
               "Failed to get account for {address:?}: {cause:?}"
            )
         }
         DatabaseError::GetStorage(address, index, cause) => {
            write!(
               f,
               "Failed to get storage for {address:?} at {index:?}: {cause:?}"
            )
         }
         DatabaseError::GetBlockHash(number, cause) => {
            write!(
               f,
               "Failed to get block hash for {number}: {cause:?}"
            )
         }
         DatabaseError::BackendFetchRequestError => f.write_str("Backend Request Error"),
         DatabaseError::ChannelRecvError => f.write_str("Channel recv error"),
      }
   }
}

impl std::error::Error for DatabaseError {
   fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
      match self {
         // `transparent` forwards the inner error's source rather than returning the inner itself.
         DatabaseError::Recv(err) => err.source(),
         DatabaseError::Send(err) => err.source(),
         _ => None,
      }
   }
}

impl From<RecvError> for DatabaseError {
   fn from(err: RecvError) -> Self {
      DatabaseError::Recv(err)
   }
}

impl From<SendError> for DatabaseError {
   fn from(err: SendError) -> Self {
      DatabaseError::Send(err)
   }
}

impl<T> From<TrySendError<T>> for DatabaseError {
   fn from(err: TrySendError<T>) -> Self {
      err.into_send_error().into()
   }
}

#[allow(dead_code)]
impl DatabaseError {
   // Create a new error with a message
   pub fn msg(msg: impl Into<String>) -> Self {
      DatabaseError::Message(msg.into())
   }
}

impl DBErrorMarker for DatabaseError {}

// Result alias with `DatabaseError` as error
pub type DatabaseResult<T> = Result<T, DatabaseError>;
