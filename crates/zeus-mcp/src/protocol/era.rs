//! Which revision one request speaks, decided per request and never per connection.
//!
//! The stateless revision removed the handshake, so a client tells the server what it speaks every time
//! it asks for something. The handshake revision has no such field: it negotiated once, at `initialize`,
//! and every message after that is plain. One endpoint therefore has to recognise both, and the only
//! honest signal is the request itself — the presence of the modern `_meta` fields, or the method name
//! `initialize`. Keying the fallback to one error code, as some clients do, is exactly what the protocol
//! warns against.

use super::{LEGACY_VERSION, LEGACY_VERSIONS, MODERN_VERSION, meta};
use crate::error::ProtocolError;
use serde_json::Value;

/// What one request speaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Era {
   /// A client that opened with `initialize`.
   Legacy,
   /// A client that states its revision on every request.
   Modern {
      /// What the client called itself, when it said — the audit entry's client field.
      client_info: Option<String>,
   },
}

impl Era {
   pub const fn is_modern(&self) -> bool {
      matches!(self, Self::Modern { .. })
   }

   /// The word the status tool and the log use.
   pub const fn label(&self) -> &'static str {
      match self {
         Self::Legacy => "legacy",
         Self::Modern { .. } => "modern",
      }
   }

   /// What the harness called itself, if it said.
   pub fn client_info(&self) -> Option<&str> {
      match self {
         Self::Legacy => None,
         Self::Modern { client_info } => client_info.as_deref(),
      }
   }
}

/// The headers the modern era defines, as the transport read them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
   pub protocol_version: Option<String>,
   pub method: Option<String>,
   pub name: Option<String>,
}

/// Decide which era a request speaks, and refuse a modern one this build cannot serve.
pub fn detect(method: &str, params: Option<&Value>) -> Result<Era, ProtocolError> {
   // The handshake only exists in the legacy era: a client that sends it has not met a modern server.
   if method == "initialize" {
      return Ok(Era::Legacy);
   }

   // A legacy client may still send `_meta` for its progress token, so the marker is the protocol
   // version inside it, not `_meta` itself.
   let Some(version) = params
      .and_then(|params| params.get("_meta"))
      .and_then(|meta| meta.get(meta::PROTOCOL_VERSION))
   else {
      return Ok(Era::Legacy);
   };

   let Some(version) = version.as_str() else {
      return Err(ProtocolError::missing_meta(
         meta::PROTOCOL_VERSION,
      ));
   };

   if !version.eq_ignore_ascii_case(MODERN_VERSION) {
      return Err(ProtocolError::unsupported_version(
         version,
         &[MODERN_VERSION],
      ));
   }

   let client_capabilities = params
      .and_then(|params| params.get("_meta"))
      .and_then(|meta| meta.get(meta::CLIENT_CAPABILITIES))
      .ok_or_else(|| ProtocolError::missing_meta(meta::CLIENT_CAPABILITIES))?;

   if !client_capabilities.is_object() {
      return Err(ProtocolError::missing_meta(
         meta::CLIENT_CAPABILITIES,
      ));
   }

   let client_info = params
      .and_then(|params| params.get("_meta"))
      .and_then(|meta| meta.get(meta::CLIENT_INFO))
      .and_then(describe_client);

   Ok(Era::Modern { client_info })
}

/// Check the headers against the body they arrived with.
///
/// A modern request must carry the revision and the method, and the name header for the two methods
/// that take one. A legacy client is told its negotiated revision back, so a header naming a revision no
/// handshake could have produced is a client bug worth naming. The version comparison is
/// case-insensitive, which is what the protocol asks of a version header.
pub fn check_headers(
   era: &Era,
   headers: &Headers,
   method: &str,
   name: Option<&str>,
) -> Result<(), ProtocolError> {
   match era {
      Era::Legacy => {
         if let Some(version) = &headers.protocol_version
            && !LEGACY_VERSIONS.iter().any(|known| known.eq_ignore_ascii_case(version))
         {
            return Err(ProtocolError::header_mismatch(
               "MCP-Protocol-Version",
               LEGACY_VERSION,
               Some(version),
            ));
         }
      }
      Era::Modern { .. } => {
         let version = headers.protocol_version.as_deref().ok_or_else(|| {
            ProtocolError::header_mismatch("MCP-Protocol-Version", MODERN_VERSION, None)
         })?;

         if !version.eq_ignore_ascii_case(MODERN_VERSION) {
            return Err(ProtocolError::header_mismatch(
               "MCP-Protocol-Version",
               MODERN_VERSION,
               Some(version),
            ));
         }

         match headers.method.as_deref() {
            Some(found) if found == method => {}
            found => {
               return Err(ProtocolError::header_mismatch(
                  "Mcp-Method",
                  method,
                  found,
               ));
            }
         }

         if let Some(name) = name {
            match headers.name.as_deref() {
               Some(found) if found == name => {}
               found => {
                  return Err(ProtocolError::header_mismatch(
                     "Mcp-Name", name, found,
                  ));
               }
            }
         }
      }
   }

   Ok(())
}

/// Whether `method` is one whose `params` carry a name the `Mcp-Name` header must repeat.
pub fn names_an_object(method: &str) -> bool {
   matches!(
      method,
      "tools/call" | "resources/read" | "prompts/get"
   )
}

/// The client as one word: `name/version`, or whichever half it sent.
fn describe_client(info: &Value) -> Option<String> {
   let name = info.get("name").and_then(Value::as_str);
   let version = info.get("version").and_then(Value::as_str);

   match (name, version) {
      (Some(name), Some(version)) => Some(format!("{name}/{version}")),
      (Some(name), None) => Some(name.to_owned()),
      (None, Some(version)) => Some(version.to_owned()),
      (None, None) => None,
   }
}
