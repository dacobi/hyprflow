use crate::session::BraveProfile;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum BraveError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Default path to Brave's Local State file on Linux.
pub fn local_state_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("BraveSoftware/Brave-Browser/Local State")
}

/// Read and parse profiles from the Local State file.
pub fn read_profiles() -> Result<Vec<BraveProfile>, BraveError> {
    let path = local_state_path();
    if !path.exists() {
        return Ok(vec![]);
    }
    let content = std::fs::read_to_string(path)?;
    Ok(parse_profiles_from_local_state(&content)?)
}

/// Parse profile info from Local State JSON content.
pub fn parse_profiles_from_local_state(
    json_str: &str,
) -> Result<Vec<BraveProfile>, serde_json::Error> {
    let value: Value = serde_json::from_str(json_str)?;
    let profiles = value
        .get("profile")
        .and_then(|p| p.get("info_cache"))
        .and_then(|c| c.as_object())
        .map(|cache| {
            cache
                .iter()
                .map(|(dir, info)| BraveProfile {
                    directory: dir.clone(),
                    name: info
                        .get("name")
                        .and_then(|n| n.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(dir)
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(profiles)
}

/// Filter profiles to only include those with a workspace mapping.
/// When `profile_workspaces` is `None`, all profiles are kept (backward compat).
pub fn filter_profiles_by_config(
    profiles: Vec<BraveProfile>,
    profile_workspaces: Option<&HashMap<String, i32>>,
) -> Vec<BraveProfile> {
    match profile_workspaces {
        Some(mappings) => profiles
            .into_iter()
            .filter(|p| mappings.contains_key(&p.directory))
            .collect(),
        None => profiles,
    }
}

/// Filter profiles to only include those targeting `workspace`.
///
/// A profile's target workspace is resolved from `profile_workspaces`,
/// falling back to `default_workspace` (or `1` if unset) — matching restore.
pub fn filter_profiles_by_workspace(
    profiles: Vec<BraveProfile>,
    profile_workspaces: Option<&HashMap<String, i32>>,
    default_workspace: Option<i32>,
    workspace: i32,
) -> Vec<BraveProfile> {
    let default_ws = default_workspace.unwrap_or(1);
    profiles
        .into_iter()
        .filter(|p| {
            let target_ws = profile_workspaces
                .and_then(|m| m.get(&p.directory))
                .copied()
                .unwrap_or(default_ws);
            target_ws == workspace
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_local_state_profiles() {
        let json = r#"{
            "profile": {
                "info_cache": {
                    "Default": {"name": "Credifit"},
                    "Profile 1": {"name": "LinkPJ"},
                    "Profile 2": {"name": "ABRH Bahia"}
                }
            }
        }"#;
        let profiles = parse_profiles_from_local_state(json).unwrap();
        assert_eq!(profiles.len(), 3);
        assert!(profiles
            .iter()
            .any(|p| p.directory == "Default" && p.name == "Credifit"));
        assert!(profiles
            .iter()
            .any(|p| p.directory == "Profile 1" && p.name == "LinkPJ"));
    }

    #[test]
    fn test_parse_local_state_empty() {
        let json = r#"{"profile": {"info_cache": {}}}"#;
        let profiles = parse_profiles_from_local_state(json).unwrap();
        assert!(profiles.is_empty());
    }

    #[test]
    fn test_parse_local_state_empty_name_falls_back_to_directory() {
        let json = r#"{"profile": {"info_cache": {"Default": {"name": ""}}}}"#;
        let profiles = parse_profiles_from_local_state(json).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(
            profiles[0].name, "Default",
            "empty name should fall back to directory"
        );
    }

    #[test]
    fn test_parse_local_state_missing_field() {
        let json = r#"{"other": "data"}"#;
        let profiles = parse_profiles_from_local_state(json).unwrap();
        assert!(profiles.is_empty());
    }

    #[test]
    fn test_filter_profiles_by_config_with_mappings() {
        let profiles = vec![
            BraveProfile {
                directory: "Default".to_string(),
                name: "Credifit".to_string(),
            },
            BraveProfile {
                directory: "Profile 1".to_string(),
                name: "LinkPJ".to_string(),
            },
            BraveProfile {
                directory: "Profile 2".to_string(),
                name: "ABRH".to_string(),
            },
        ];
        let mappings = HashMap::from([("Default".to_string(), 1), ("Profile 1".to_string(), 6)]);
        let filtered = filter_profiles_by_config(profiles, Some(&mappings));
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().any(|p| p.directory == "Default"));
        assert!(filtered.iter().any(|p| p.directory == "Profile 1"));
        assert!(!filtered.iter().any(|p| p.directory == "Profile 2"));
    }

    #[test]
    fn test_filter_profiles_by_config_without_mappings_keeps_all() {
        let profiles = vec![
            BraveProfile {
                directory: "Default".to_string(),
                name: "Credifit".to_string(),
            },
            BraveProfile {
                directory: "Profile 1".to_string(),
                name: "LinkPJ".to_string(),
            },
        ];
        let filtered = filter_profiles_by_config(profiles, None);
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn test_filter_profiles_by_workspace_keeps_matching() {
        let profiles = vec![
            BraveProfile {
                directory: "Default".to_string(),
                name: "Credifit".to_string(),
            },
            BraveProfile {
                directory: "Profile 1".to_string(),
                name: "LinkPJ".to_string(),
            },
            BraveProfile {
                directory: "Profile 2".to_string(),
                name: "Other".to_string(),
            },
        ];
        let mappings = HashMap::from([("Default".to_string(), 1), ("Profile 1".to_string(), 6)]);
        let filtered = filter_profiles_by_workspace(profiles, Some(&mappings), Some(1), 6);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].directory, "Profile 1");
    }

    #[test]
    fn test_filter_profiles_by_workspace_uses_default_workspace() {
        let profiles = vec![BraveProfile {
            directory: "Profile 9".to_string(),
            name: "Unmapped".to_string(),
        }];
        let mappings = HashMap::from([("Default".to_string(), 1)]);
        let matching =
            filter_profiles_by_workspace(profiles.clone(), Some(&mappings), Some(3), 3);
        assert_eq!(matching.len(), 1);
        let non_matching = filter_profiles_by_workspace(profiles, Some(&mappings), Some(3), 2);
        assert!(non_matching.is_empty());
    }
}
