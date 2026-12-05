//! The arguments a tool call carries, checked against the schema its descriptor advertises.
//!
//! Every schema is a closed object — [`super::schemas`] pins that invariant over the whole table — but a
//! schema is data a harness reads, not a filter the server ran. A handler picks the fields it knows out of
//! the object with `get`, so without this pass a mistyped key is not a typo the model hears about: it is a
//! default the flow acts on. `dryRun` reads as "no dry run" and broadcasts; `token` absent sends the coin.
//!
//! The pass implements the subset of JSON Schema this table uses — `type`, `properties`, `required`,
//! `additionalProperties`, `items`, `minimum`, `maximum` and `anyOf` — and every keyword it does not
//! know is skipped rather than guessed at, so a schema growing a constraint this pass does not model
//! keeps working instead of refusing valid calls. An `enum` is deliberately left to the handler: each
//! one refuses an outside value with the sentence that says why (a delegation names the zero address, a
//! revoke names the shapes it knows), and a generic "one of the listed values" loses that.

use super::ToolSpec;
use crate::error::ToolError;
use serde_json::Value;

/// Check one call's arguments against the descriptor's own schema.
pub fn check(spec: &ToolSpec, arguments: &Value) -> Result<(), ToolError> {
   let schema: Value = serde_json::from_str(spec.schema).map_err(|error| {
      ToolError::internal(format!(
         "{}'s argument schema is not readable: {error}",
         spec.name
      ))
      .with_hint("This is a bug in Zeus: nothing about this call is wrong.")
   })?;

   check_value(&schema, arguments, "", spec.name)
}

/// Check one value against one schema node, naming the field in a refusal.
fn check_value(schema: &Value, value: &Value, path: &str, tool: &str) -> Result<(), ToolError> {
   let Some(schema) = schema.as_object() else {
      return Ok(());
   };

   // A combinator this pass cannot evaluate is not a reason to refuse a call the handler may accept.
   if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
      let accepted = branches.iter().any(|branch| check_value(branch, value, path, tool).is_ok());

      return match accepted {
         true => Ok(()),
         false => Err(refusal(
            path,
            tool,
            "one of the shapes the tool declares",
         )),
      };
   }

   if let Some(kind) = schema.get("type").and_then(Value::as_str)
      && !matches_type(kind, value)
   {
      return Err(refusal(path, tool, kind));
   }

   if let Some(bound) = schema.get("minimum").and_then(Value::as_f64)
      && value.as_f64().is_some_and(|number| number < bound)
   {
      return Err(ToolError::validation(format!(
         "{} is below the minimum {bound}",
         field(path, tool)
      )));
   }

   if let Some(bound) = schema.get("maximum").and_then(Value::as_f64)
      && value.as_f64().is_some_and(|number| number > bound)
   {
      return Err(ToolError::validation(format!(
         "{} is above the maximum {bound}",
         field(path, tool)
      )));
   }

   if let Some(object) = value.as_object() {
      let properties = schema.get("properties").and_then(Value::as_object);

      if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
         for key in object.keys() {
            if !properties.is_some_and(|declared| declared.contains_key(key)) {
               let mut taken: Vec<&str> = properties
                  .map(|declared| declared.keys().map(String::as_str).collect())
                  .unwrap_or_default();

               taken.sort_unstable();

               return Err(ToolError::validation(format!(
                  "{tool} has no argument `{key}`{}",
                  match taken.is_empty() {
                     true => String::new(),
                     false => format!(": it takes {}", taken.join(", ")),
                  }
               ))
               .with_hint(
                  "An unknown argument is refused, never ignored: a retry with the field the tool                    declares is the fix.",
               ));
            }
         }
      }

      if let Some(properties) = properties {
         for (name, child) in properties {
            let Some(field) = object.get(name) else {
               continue;
            };

            // A null optional field is the caller saying "leave it out": the readers accept that, and
            // so does this pass. A required field is checked for null below.
            if field.is_null() {
               continue;
            }

            check_value(child, field, &join(path, name), tool)?;
         }
      }

      if let Some(required) = schema.get("required").and_then(Value::as_array) {
         for name in required.iter().filter_map(Value::as_str) {
            if object.get(name).is_none_or(Value::is_null) {
               return Err(ToolError::validation(format!(
                  "{tool} requires `{}`",
                  join(path, name)
               )));
            }
         }
      }
   }

   if let Some(items) = schema.get("items")
      && let Some(list) = value.as_array()
   {
      for (index, item) in list.iter().enumerate() {
         check_value(items, item, &format!("{path}[{index}]"), tool)?;
      }
   }

   Ok(())
}

/// Whether one JSON value answers one schema type name.
fn matches_type(kind: &str, value: &Value) -> bool {
   match kind {
      "object" => value.is_object(),
      "array" => value.is_array(),
      "string" => value.is_string(),
      "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
      "number" => value.is_number(),
      "boolean" => value.is_boolean(),
      "null" => value.is_null(),
      // A type name this build does not model is not a reason to refuse the call.
      _ => true,
   }
}

/// The refusal naming a value that is not the shape its schema declares.
fn refusal(path: &str, tool: &str, expected: &str) -> ToolError {
   ToolError::validation(format!(
      "{} must be {expected}",
      field(path, tool)
   ))
}

/// How one field is named in a refusal: the tool, then the path inside its arguments.
fn field(path: &str, tool: &str) -> String {
   match path.is_empty() {
      true => tool.to_owned(),
      false => format!("{tool}'s `{path}`"),
   }
}

/// One step inside an argument object.
fn join(path: &str, name: &str) -> String {
   match path.is_empty() {
      true => name.to_owned(),
      false => format!("{path}.{name}"),
   }
}

#[cfg(test)]
mod tests {
   use super::check;
   use crate::tools::{ToolSpec, find};

   fn spec(name: &str) -> &'static ToolSpec {
      find(name).expect("a tool in the table")
   }

   fn send(extra: (&str, serde_json::Value)) -> serde_json::Value {
      let mut arguments = serde_json::json!({
          "wallet": "0x0000000000000000000000000000000000000001",
          "chain": 1,
          "to": "0x0000000000000000000000000000000000000002",
          "amount": "1",
      });

      arguments[extra.0] = extra.1;

      arguments
   }

   #[test]
   fn a_mistyped_optional_key_is_refused_rather_than_defaulted() {
      for key in ["tokenAddress", "dryRun", "actionId"] {
         let error = check(
            spec("tx_send"),
            &send((key, serde_json::json!(true))),
         )
         .expect_err("an argument the schema does not declare is refused");

         assert!(
            error.to_string().contains(key),
            "the refusal names {key}: {error}"
         );
      }
   }

   #[test]
   fn a_declared_call_passes_and_an_optional_null_is_left_out() {
      check(
         spec("tx_send"),
         &send(("token", serde_json::Value::Null)),
      )
      .expect("a null token is the caller leaving it out");

      check(
         spec("tx_send"),
         &send(("dry_run", serde_json::json!(true))),
      )
      .expect("a declared dry_run is a simulation");
   }

   #[test]
   fn a_missing_required_field_is_named() {
      let error = check(
         spec("tx_send"),
         &serde_json::json!({"wallet": "0x0000000000000000000000000000000000000001", "chain": 1}),
      )
      .expect_err("to and amount are required");

      assert!(error.to_string().contains("to"), "{error}");
   }

   #[test]
   fn a_value_of_the_wrong_type_is_refused() {
      let error = check(
         spec("tx_send"),
         &send(("chain", serde_json::json!("1"))),
      )
      .expect_err("chain is an integer");

      assert!(error.to_string().contains("chain"), "{error}");
   }
}
