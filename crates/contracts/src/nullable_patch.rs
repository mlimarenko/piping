//! Wire-level serde adapters shared by product DTOs and domain wire types.

use serde::{Deserialize, Deserializer};

/// Preserve omission versus explicit null on a nullable update field.
///
/// Use with `#[serde(default)]` so only a present key calls this adapter:
/// omission means "keep the current value", `null` means "clear it", and a
/// value assigns it.
pub fn deserialize_nullable_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[cfg(test)]
mod tests {
    use super::deserialize_nullable_patch;
    use serde::Deserialize;
    use uuid::Uuid;

    #[test]
    fn nullable_updates_distinguish_omission_null_and_value() -> Result<(), serde_json::Error> {
        #[derive(Deserialize)]
        struct Update {
            #[serde(default, deserialize_with = "deserialize_nullable_patch")]
            association: Option<Option<Uuid>>,
        }
        let absent: Update = serde_json::from_value(serde_json::json!({}))?;
        let clear: Update = serde_json::from_value(serde_json::json!({"association":null}))?;
        let id = Uuid::now_v7();
        let assign: Update = serde_json::from_value(serde_json::json!({"association":id}))?;
        assert_eq!(absent.association, None);
        assert_eq!(clear.association, Some(None));
        assert_eq!(assign.association, Some(Some(id)));
        Ok(())
    }
}
