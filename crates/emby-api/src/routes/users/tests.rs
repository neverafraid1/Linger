use super::*;
use emby_app::user_helpers::preserve_private_user_configuration;

#[test]
fn empty_password_represents_an_unconfigured_emby_password() {
    assert_eq!(password_hash_for("").unwrap(), "");
    assert!(verify_password("", ""));
    assert!(!verify_password("not-empty", ""));
}

#[test]
fn create_user_ignores_non_contract_password_field() {
    let request: CreateUserBody = serde_json::from_value(json!({
        "Name": "compat-user",
        "Password": "must-not-be-applied"
    }))
    .unwrap();

    assert_eq!(request.name.as_deref(), Some("compat-user"));
}

#[test]
fn linlang_create_user_accepts_optional_password_in_pascal_or_camel_case() {
    let pascal: CreateLinlangUserBody = serde_json::from_value(json!({
        "Name": "admin-created",
        "Password": "strong-password"
    }))
    .unwrap();
    assert_eq!(pascal.name.as_deref(), Some("admin-created"));
    assert_eq!(pascal.password.as_deref(), Some("strong-password"));

    let lower: CreateLinlangUserBody = serde_json::from_value(json!({
        "name": "no-pw-user"
    }))
    .unwrap();
    assert_eq!(lower.name.as_deref(), Some("no-pw-user"));
    assert_eq!(lower.password, None);

    let defaults = default_user_policy();
    assert_eq!(defaults["EnableContentDownloading"], json!(false));
}

#[test]
fn user_defaults_follow_reference_emby_and_hide_legacy_fields() {
    let policy = effective_user_policy(&json!({
        "IsHidden": true,
        "EnableLiveTvManagement": true,
        "EnableLiveTvAccess": true,
        "BlockedFolders": ["legacy-folder"],
        "AuthenticationProviderId": null,
    }));
    let configuration = effective_user_configuration(&json!({
        "AudioLanguagePreference": null,
        "EnableNextEpisodeAutoPlay": false,
    }));

    assert_eq!(policy["IsHidden"], true);
    assert_eq!(policy["IsHiddenRemotely"], true);
    assert_eq!(policy["EnableSubtitleManagement"], false);
    assert_eq!(policy["EnableLiveTvManagement"], false);
    assert_eq!(policy["EnableLiveTvAccess"], false);
    assert!(policy.get("BlockedFolders").is_none());
    assert!(policy.get("AuthenticationProviderId").is_none());
    assert_eq!(configuration["SubtitleMode"], "Smart");
    assert_eq!(configuration["EnableNextEpisodeAutoPlay"], false);
    assert!(configuration.get("AudioLanguagePreference").is_none());
}

#[test]
fn access_schedule_whole_hours_use_embys_integer_json_representation() {
    let mut policy: Value = serde_json::from_value(json!({
        "AccessSchedules": [
            { "DayOfWeek": "Everyday", "StartHour": 0.0, "EndHour": 1.0 },
            { "DayOfWeek": "Monday", "StartHour": 1.5, "EndHour": 23.99 }
        ]
    }))
    .unwrap();

    normalize_access_schedule_hours(policy.as_object_mut().unwrap());

    assert_eq!(policy["AccessSchedules"][0]["StartHour"], json!(0));
    assert_eq!(policy["AccessSchedules"][0]["EndHour"], json!(1));
    assert_eq!(policy["AccessSchedules"][1]["StartHour"], json!(1.5));
    assert_eq!(policy["AccessSchedules"][1]["EndHour"], json!(23.99));
}

#[test]
fn password_reset_pin_comparison_requires_the_whole_pin() {
    assert!(password_reset_pin_matches("012345", "012345"));
    assert!(!password_reset_pin_matches("012345", "012346"));
    assert!(!password_reset_pin_matches("012345", "01234"));
}

#[test]
fn full_configuration_updates_cannot_undo_library_display_preferences() {
    let existing = json!({
        "OrderedViews": ["first", "second"],
        "LinlangLibraryDisplayConfigured": true,
        "LinlangLibraryDisplayOrder": ["first", "hidden", "second"],
        "DisplayPreferences": { "home": "grid" },
    });
    let replacement = json!({
        "OrderedViews": [],
        "EnableNextEpisodeAutoPlay": false,
    });

    let preserved = preserve_private_user_configuration(&existing, &replacement);
    assert_eq!(preserved["OrderedViews"], json!(["first", "second"]));
    assert_eq!(preserved["LinlangLibraryDisplayConfigured"], true);
    assert_eq!(
        preserved["LinlangLibraryDisplayOrder"],
        json!(["first", "hidden", "second"])
    );
    assert_eq!(preserved["DisplayPreferences"]["home"], "grid");
    assert_eq!(preserved["EnableNextEpisodeAutoPlay"], false);
}
