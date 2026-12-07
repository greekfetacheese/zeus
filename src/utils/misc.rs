pub use crate::core::estimate_tx_cost;
pub use crate::core::platform::{TimeStamp, malloc_trim, truncate_address, truncate_hash};

pub fn truncate_symbol_or_name(string: &str, max_chars: usize) -> String {
   if string.chars().count() > max_chars {
      // Take the first `max_chars` characters and collect them into a new String
      let truncated: String = string.chars().take(max_chars).collect();
      format!("{}...", truncated)
   } else {
      string.to_string()
   }
}
