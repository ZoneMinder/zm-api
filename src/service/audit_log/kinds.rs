//! The kinds of object the audit log knows: which table a kind lives in, what
//! it is called, and which of its fields may be shown.
//!
//! `plain` and `address` are lists of what may be written down. A field on
//! neither is still named when it changes, but its value is not: that covers
//! passwords, tokens and keys, free text someone may have typed one into, and
//! any column ZoneMinder adds later.

use std::sync::LazyLock;

use sea_orm::{EntityTrait, IdenStatic, Iterable};

/// How a kind's objects are named for a reader.
#[derive(Debug, Clone, Copy)]
pub enum Label {
    None,
    /// The object's own field, by its API name.
    Own(&'static str),
    /// Objects that only join others: the name of each, by the field that
    /// holds its id and the kind it is.
    Joined(&'static [(&'static str, &'static str)]),
}

#[derive(Debug)]
pub struct Kind {
    pub name: &'static str,
    pub table: String,
    /// Every column: its name in the database and in the API.
    pub columns: Vec<(&'static str, String)>,
    pub label: Label,
    /// Fields whose value is recorded.
    pub plain: &'static [&'static str],
    /// Fields that hold an address: only its scheme, host and port are.
    pub address: &'static [&'static str],
    /// Fields that change by themselves, so not a sign of what a user did.
    pub ignore: &'static [&'static str],
    /// The fields worth recording when one is added or removed. Empty: all.
    pub summary: &'static [&'static str],
}

impl Kind {
    /// The API's name for a database column.
    pub fn field(&self, column: &str) -> Option<&str> {
        self.columns
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(column))
            .map(|(_, field)| field.as_str())
    }

    /// The database column behind one of the API's field names.
    pub fn column(&self, field: &str) -> Option<&'static str> {
        self.columns
            .iter()
            .find(|(_, name)| name == field)
            .map(|(column, _)| *column)
    }
}

/// `SaveJpeGs` as `save_jpe_gs`: a column's Rust name as the API spells it.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn kind<E>(name: &'static str, label: Label, plain: &'static [&'static str]) -> Kind
where
    E: EntityTrait + Default,
    E::Column: std::fmt::Debug,
{
    Kind {
        name,
        table: E::default().table_name().to_string(),
        columns: E::Column::iter()
            .map(|c| (c.as_str(), snake(&format!("{c:?}"))))
            .collect(),
        label,
        plain,
        address: &[],
        ignore: &[],
        summary: &[],
    }
}

/// Objects with no row of their own to read.
pub const WITHOUT_TABLE: &[&str] = &["system", "daemon", "log", "audit_log", "route"];

pub fn find(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

const NAME: Label = Label::Own("name");
const MONITOR: Label = Label::Joined(&[("monitor_id", "monitor")]);

const PERMISSIONS: [&str; 8] = [
    "stream",
    "events",
    "control",
    "monitors",
    "groups",
    "devices",
    "snapshots",
    "system",
];

pub static KINDS: LazyLock<Vec<Kind>> = LazyLock::new(|| {
    use crate::entity as e;
    vec![
        // Accounts and access.
        Kind {
            // Logging out moves the first, and so does changing the password.
            ignore: &["token_min_expiry"],
            ..kind::<e::users::Entity>(
                "user",
                Label::Own("username"),
                &[
                    "id",
                    "username",
                    "enabled",
                    "api_enabled",
                    "role_id",
                    "language",
                    "home_view",
                    "max_bandwidth",
                    PERMISSIONS[0],
                    PERMISSIONS[1],
                    PERMISSIONS[2],
                    PERMISSIONS[3],
                    PERMISSIONS[4],
                    PERMISSIONS[5],
                    PERMISSIONS[6],
                    PERMISSIONS[7],
                ],
            )
        },
        kind::<e::user_roles::Entity>(
            "role",
            NAME,
            &[
                "id",
                "name",
                "description",
                PERMISSIONS[0],
                PERMISSIONS[1],
                PERMISSIONS[2],
                PERMISSIONS[3],
                PERMISSIONS[4],
                PERMISSIONS[5],
                PERMISSIONS[6],
                PERMISSIONS[7],
            ],
        ),
        kind::<e::monitors_permissions::Entity>(
            "monitor_permission",
            Label::Joined(&[("user_id", "user"), ("monitor_id", "monitor")]),
            &["id", "user_id", "monitor_id", "permission"],
        ),
        kind::<e::groups_permissions::Entity>(
            "group_permission",
            Label::Joined(&[("user_id", "user"), ("group_id", "group")]),
            &["id", "user_id", "group_id", "permission"],
        ),
        kind::<e::role_monitors_permissions::Entity>(
            "role_monitor_permission",
            Label::Joined(&[("role_id", "role"), ("monitor_id", "monitor")]),
            &["id", "role_id", "monitor_id", "permission"],
        ),
        kind::<e::role_groups_permissions::Entity>(
            "role_group_permission",
            Label::Joined(&[("role_id", "role"), ("group_id", "group")]),
            &["id", "role_id", "group_id", "permission"],
        ),
        // Preferences are free text under a name of the client's choosing.
        kind::<e::user_preferences::Entity>("user_preference", NAME, &["id", "user_id", "name"]),
        // Monitors and what hangs off them.
        Kind {
            address: &[
                "path",
                "second_path",
                "host",
                "device",
                "onvif_url",
                "control_address",
            ],
            ignore: &["last_width", "last_height", "zone_count"],
            summary: &[
                "id",
                "name",
                "type",
                "function",
                "capturing",
                "analysing",
                "recording",
                "decoding",
                "server_id",
                "storage_id",
                "path",
                "second_path",
                "host",
                "device",
                "width",
                "height",
                "user",
                "pass",
                "onvif_url",
                "onvif_username",
                "onvif_password",
            ],
            ..kind::<e::monitors::Entity>("monitor", NAME, MONITOR_FIELDS)
        },
        kind::<e::zones::Entity>(
            "zone",
            NAME,
            &[
                "id",
                "monitor_id",
                "name",
                "type",
                "units",
                "num_coords",
                "coords",
                "area",
                "alarm_rgb",
                "check_method",
                "min_pixel_threshold",
                "max_pixel_threshold",
                "min_alarm_pixels",
                "max_alarm_pixels",
                "filter_x",
                "filter_y",
                "min_filter_pixels",
                "max_filter_pixels",
                "min_blob_pixels",
                "max_blob_pixels",
                "min_blobs",
                "max_blobs",
                "overload_frames",
                "extend_alarm_frames",
                "object_coords",
            ],
        ),
        kind::<e::zone_presets::Entity>(
            "zone_preset",
            NAME,
            &[
                "id",
                "name",
                "type",
                "units",
                "check_method",
                "min_pixel_threshold",
                "max_pixel_threshold",
                "min_alarm_pixels",
                "max_alarm_pixels",
                "filter_x",
                "filter_y",
                "min_filter_pixels",
                "max_filter_pixels",
                "min_blob_pixels",
                "max_blob_pixels",
                "min_blobs",
                "max_blobs",
                "overload_frames",
                "extend_alarm_frames",
            ],
        ),
        // `schedule` and `audio_file` are harmless; `label` is a button's text.
        kind::<e::monitor_actions::Entity>(
            "monitor_action",
            Label::Own("label"),
            &[
                "id",
                "monitor_id",
                "trigger_on",
                "schedule",
                "action_type",
                "target_monitor_id",
                "audio_file",
                "label",
                "enabled",
                "sequence",
            ],
        ),
        Kind {
            address: &["host", "path", "device", "control_address"],
            ..kind::<e::monitor_presets::Entity>(
                "monitor_preset",
                NAME,
                &[
                    "id",
                    "model_id",
                    "name",
                    "type",
                    "channel",
                    "format",
                    "protocol",
                    "method",
                    "width",
                    "height",
                    "palette",
                    "max_fps",
                    "controllable",
                    "control_id",
                    "default_rate",
                    "default_scale",
                ],
            )
        },
        kind::<e::monitor_status::Entity>("monitor_status", MONITOR, &["monitor_id", "status"]),
        kind::<e::monitor_pipeline::Entity>(
            "monitor_pipeline",
            MONITOR,
            &["monitor_id", "version"],
        ),
        kind::<e::zmnext_monitor::Entity>("monitor_zmnext", MONITOR, &["monitor_id", "enabled"]),
        kind::<e::zmnext_detection::Entity>("monitor_detection", MONITOR, &["monitor_id"]),
        kind::<e::zmnext_vision_monitor::Entity>(
            "monitor_vision",
            MONITOR,
            &["monitor_id", "describe_events", "review_events"],
        ),
        Kind {
            address: &["server_url"],
            ..kind::<e::zmnext_vision_provider::Entity>(
                "vision_provider",
                Label::Own("provider"),
                &["id", "provider", "model", "allow_data_collection"],
            )
        },
        kind::<e::triggers_x10::Entity>(
            "x10_trigger",
            MONITOR,
            &["monitor_id", "activation", "alarm_input", "alarm_output"],
        ),
        kind::<e::controls::Entity>("control", NAME, CONTROL_FIELDS),
        kind::<e::control_presets::Entity>(
            "control_preset",
            Label::Own("label"),
            &["monitor_id", "preset", "label"],
        ),
        // Groups.
        kind::<e::groups::Entity>("group", NAME, &["id", "name", "parent_id"]),
        kind::<e::groups_monitors::Entity>(
            "group_monitor",
            Label::Joined(&[("group_id", "group"), ("monitor_id", "monitor")]),
            &["id", "group_id", "monitor_id"],
        ),
        // The system. An s3fs `url` carries the bucket's keys.
        Kind {
            address: &["url"],
            ignore: &["disk_space"],
            ..kind::<e::storage::Entity>(
                "storage",
                NAME,
                &[
                    "id",
                    "path",
                    "name",
                    "type",
                    "scheme",
                    "server_id",
                    "do_delete",
                    "enabled",
                ],
            )
        },
        Kind {
            address: &["hostname"],
            ignore: SERVER_READINGS,
            ..kind::<e::servers::Entity>(
                "server",
                NAME,
                &[
                    "id",
                    "protocol",
                    "port",
                    "path_to_index",
                    "path_to_zms",
                    "path_to_api",
                    "name",
                    "state_id",
                    "zmstats",
                    "zmaudit",
                    "zmtrigger",
                    "zmeventnotification",
                    "latitude",
                    "longitude",
                ],
            )
        },
        // `value` is shown for some options only: see `mask::setting`.
        kind::<e::config::Entity>("setting", NAME, &["id", "name"]),
        kind::<e::states::Entity>("state", NAME, &["id", "name", "definition", "is_active"]),
        // A command line may hold a password.
        kind::<e::cron_jobs::Entity>(
            "cron_job",
            NAME,
            &["id", "name", "enabled", "schedule", "server_id"],
        ),
        kind::<e::menu_items::Entity>(
            "menu_item",
            Label::Own("menu_key"),
            &[
                "id",
                "menu_key",
                "enabled",
                "label",
                "sort_order",
                "icon",
                "icon_type",
            ],
        ),
        kind::<e::encoder_templates::Entity>(
            "encoder_template",
            NAME,
            &["id", "encoder", "name", "description"],
        ),
        // `token` is the phone's push token.
        kind::<e::notifications::Entity>(
            "notification",
            Label::Joined(&[("user_id", "user")]),
            &[
                "id",
                "user_id",
                "platform",
                "monitor_list",
                "interval",
                "push_state",
                "app_version",
                "profile",
            ],
        ),
        // Events. Notes are free text, and the counters move while it records.
        Kind {
            ignore: EVENT_READINGS,
            summary: &[
                "id",
                "name",
                "monitor_id",
                "storage_id",
                "cause",
                "start_date_time",
                "end_date_time",
                "length",
                "archived",
            ],
            ..kind::<e::events::Entity>(
                "event",
                NAME,
                &[
                    "id",
                    "name",
                    "monitor_id",
                    "storage_id",
                    "secondary_storage_id",
                    "cause",
                    "start_date_time",
                    "end_date_time",
                    "length",
                    "archived",
                    "locked",
                    "orientation",
                    "scheme",
                    "state_id",
                    "latitude",
                    "longitude",
                ],
            )
        },
        kind::<e::events_tags::Entity>(
            "event_tag",
            Label::Joined(&[("tag_id", "tag"), ("event_id", "event")]),
            &["tag_id", "event_id", "assigned_by"],
        ),
        kind::<e::tags::Entity>("tag", NAME, &["id", "name", "created_by"]),
        kind::<e::event_data::Entity>(
            "event_data",
            Label::None,
            &["id", "event_id", "monitor_id", "frame_id", "timestamp"],
        ),
        kind::<e::frames::Entity>(
            "frame",
            Label::None,
            &[
                "event_id",
                "frame_id",
                "type",
                "time_stamp",
                "delta",
                "score",
                "audio_level",
            ],
        ),
        kind::<e::stats::Entity>(
            "stat",
            Label::None,
            &[
                "id",
                "monitor_id",
                "zone_id",
                "event_id",
                "frame_id",
                "score",
            ],
        ),
        kind::<e::server_stats::Entity>(
            "server_stat",
            Label::None,
            &["id", "server_id", "time_stamp"],
        ),
        kind::<e::media_jobs::Entity>(
            "media_job",
            Label::Own("kind"),
            &[
                "id",
                "kind",
                "event_id",
                "monitor_id",
                "status",
                "created_by",
            ],
        ),
        kind::<e::snapshots::Entity>("snapshot", NAME, &["id", "name", "created_by"]),
        kind::<e::snapshots_events::Entity>(
            "snapshot_event",
            Label::Joined(&[("snapshot_id", "snapshot"), ("event_id", "event")]),
            &["id", "snapshot_id", "event_id"],
        ),
        kind::<e::object_types::Entity>("object_type", NAME, &["id", "name", "human"]),
        // The command a filter runs and who it writes to stay out.
        kind::<e::filters::Entity>(
            "filter",
            NAME,
            &[
                "id",
                "name",
                "user_id",
                "execute_interval",
                "query_json",
                "auto_archive",
                "auto_unarchive",
                "auto_video",
                "auto_upload",
                "auto_email",
                "email_format",
                "auto_message",
                "auto_execute",
                "auto_delete",
                "auto_move",
                "auto_move_to",
                "auto_copy",
                "auto_copy_to",
                "auto_tag",
                "auto_tag_id",
                "update_disk_space",
                "background",
                "concurrent",
                "lock_rows",
            ],
        ),
        kind::<e::reports::Entity>(
            "report",
            NAME,
            &[
                "id",
                "name",
                "filter_id",
                "start_date_time",
                "end_date_time",
                "interval",
                "created_by",
            ],
        ),
        kind::<e::montage_layouts::Entity>("montage_layout", NAME, &["id", "name", "user_id"]),
        // Devices and detection models.
        kind::<e::devices::Entity>("device", NAME, &["id", "name", "type"]),
        kind::<e::manufacturers::Entity>("manufacturer", NAME, &["id", "name"]),
        kind::<e::models::Entity>("model", NAME, &["id", "name", "manufacturer_id"]),
        kind::<e::ai_datasets::Entity>(
            "ai_dataset",
            NAME,
            &["id", "name", "description", "version", "num_classes"],
        ),
        kind::<e::ai_models::Entity>(
            "ai_model",
            NAME,
            &[
                "id",
                "name",
                "description",
                "framework",
                "version",
                "dataset_id",
                "enabled",
            ],
        ),
        kind::<e::ai_object_classes::Entity>(
            "ai_object_class",
            Label::Own("class_name"),
            &[
                "id",
                "dataset_id",
                "class_name",
                "class_index",
                "description",
                "aliases",
            ],
        ),
    ]
});

/// Left out, so named without a value: the user names and passwords, the
/// commands run at the start and end of an event, ffmpeg, ONVIF, Janus and
/// encoder options, MQTT topics, the RTSP stream name, the remote path (some
/// cameras take the password in it) and the notes.
const MONITOR_FIELDS: &[&str] = &[
    "id",
    "name",
    "deleted",
    "server_id",
    "storage_id",
    "manufacturer_id",
    "model_id",
    "type",
    "device_class",
    "function",
    "capturing",
    "analysing",
    "analysis_source",
    "analysis_image",
    "analysis_image_opacity",
    "object_detection",
    "object_detection_object_threshold",
    "object_detection_nms_threshold",
    "recording",
    "enabled",
    "decoding_enabled",
    "decoding",
    "what_display",
    "rtsp2_web_enabled",
    "rtsp2_web_type",
    "default_player",
    "stream_channel",
    "go2_rtc_enabled",
    "go2_rtc_disable_back_channel",
    "cpu_affinity",
    "janus_enabled",
    "janus_audio_enabled",
    "restream",
    "rtsp_user",
    "janus_rtsp_session_timeout",
    "linked_monitors",
    "triggers",
    "onvif_event_listener",
    "onvif_event_tags",
    "use_amcrest_api",
    "channel",
    "format",
    "v4l_multi_buffer",
    "v4l_captures_per_frame",
    "protocol",
    "method",
    "port",
    "width",
    "height",
    "colours",
    "palette",
    "orientation",
    "deinterlacing",
    "decoder",
    "decoder_hw_accel_name",
    "decoder_hw_accel_device",
    "save_jpe_gs",
    "video_writer",
    "output_codec",
    "output_codec_name",
    "encoder",
    "encoder_hw_accel_name",
    "encoder_hw_accel_device",
    "output_container",
    "wall_clock_timestamps",
    "record_audio",
    "audio_detection",
    "audio_threshold",
    "audio_alarm_score",
    "recording_source",
    "brightness",
    "contrast",
    "hue",
    "colour",
    "event_prefix",
    "label_format",
    "label_x",
    "label_y",
    "label_size",
    "image_buffer_count",
    "max_image_buffer_count",
    "warmup_count",
    "pre_event_count",
    "post_event_count",
    "stream_replay_buffer",
    "alarm_frame_count",
    "section_length",
    "section_length_warn",
    "event_close_mode",
    "min_section_length",
    "motion_frame_skip",
    "analysis_fps_limit",
    "analysis_update_delay",
    "max_fps",
    "alarm_max_fps",
    "fps_report_interval",
    "ref_blend_perc",
    "alarm_ref_blend_perc",
    "controllable",
    "control_id",
    "auto_stop_timeout",
    "track_motion",
    "track_delay",
    "return_location",
    "return_delay",
    "modect_during_ptz",
    "default_rate",
    "default_scale",
    "default_codec",
    "signal_check_points",
    "signal_check_colour",
    "web_colour",
    "exif",
    "sequence",
    "refresh",
    "latitude",
    "longitude",
    "rtsp_server",
    "soap_wsa_compl",
    "importance",
    "mqtt_enabled",
    "startup_delay",
];

/// What zmstats writes into `Servers` every minute.
const SERVER_READINGS: &[&str] = &[
    "status",
    "cpu_load",
    "cpu_user_percent",
    "cpu_nice_percent",
    "cpu_system_percent",
    "cpu_idle_percent",
    "cpu_usage_percent",
    "total_mem",
    "free_mem",
    "total_swap",
    "free_swap",
];

/// What the recorder and the filters write into an event as they go.
const EVENT_READINGS: &[&str] = &[
    "end_date_time",
    "width",
    "height",
    "length",
    "frames",
    "alarm_frames",
    "default_video",
    "save_jpe_gs",
    "tot_score",
    "avg_score",
    "max_score",
    "max_score_frame_id",
    "videoed",
    "uploaded",
    "emailed",
    "messaged",
    "executed",
    "disk_space",
];

/// A control profile is capability flags and ranges.
const CONTROL_FIELDS: &[&str] = &[
    "id",
    "name",
    "protocol",
    "can_wake",
    "can_sleep",
    "can_reset",
    "can_reboot",
    "can_zoom",
    "can_auto_zoom",
    "can_zoom_abs",
    "can_zoom_rel",
    "can_zoom_con",
    "min_zoom_range",
    "max_zoom_range",
    "min_zoom_step",
    "max_zoom_step",
    "has_zoom_speed",
    "min_zoom_speed",
    "max_zoom_speed",
    "can_focus",
    "can_auto_focus",
    "can_focus_abs",
    "can_focus_rel",
    "can_focus_con",
    "min_focus_range",
    "max_focus_range",
    "min_focus_step",
    "max_focus_step",
    "has_focus_speed",
    "min_focus_speed",
    "max_focus_speed",
    "can_iris",
    "can_auto_iris",
    "can_iris_abs",
    "can_iris_rel",
    "can_iris_con",
    "min_iris_range",
    "max_iris_range",
    "min_iris_step",
    "max_iris_step",
    "has_iris_speed",
    "min_iris_speed",
    "max_iris_speed",
    "can_gain",
    "can_auto_gain",
    "can_gain_abs",
    "can_gain_rel",
    "can_gain_con",
    "min_gain_range",
    "max_gain_range",
    "min_gain_step",
    "max_gain_step",
    "has_gain_speed",
    "min_gain_speed",
    "max_gain_speed",
    "can_white",
    "can_auto_white",
    "can_white_abs",
    "can_white_rel",
    "can_white_con",
    "min_white_range",
    "max_white_range",
    "min_white_step",
    "max_white_step",
    "has_white_speed",
    "min_white_speed",
    "max_white_speed",
    "has_presets",
    "num_presets",
    "has_home_preset",
    "can_set_presets",
    "can_move",
    "can_move_diag",
    "can_move_map",
    "can_move_abs",
    "can_move_rel",
    "can_move_con",
    "can_pan",
    "min_pan_range",
    "max_pan_range",
    "min_pan_step",
    "max_pan_step",
    "has_pan_speed",
    "min_pan_speed",
    "max_pan_speed",
    "has_turbo_pan",
    "turbo_pan_speed",
    "can_tilt",
    "min_tilt_range",
    "max_tilt_range",
    "min_tilt_step",
    "max_tilt_step",
    "has_tilt_speed",
    "min_tilt_speed",
    "max_tilt_speed",
    "has_turbo_tilt",
    "turbo_tilt_speed",
    "can_auto_scan",
    "num_scan_paths",
    "can_light",
    "can_indicator_light",
    "can_audio_play",
    "min_audio_file",
    "max_audio_file",
    "can_audio_volume",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_named_as_the_api_names_them() {
        let monitor = find("monitor").unwrap();
        assert_eq!(monitor.table, "Monitors");
        for (column, field) in [
            ("RTSP2WebEnabled", "rtsp2_web_enabled"),
            ("SaveJPEGs", "save_jpe_gs"),
            ("Type", "type"),
            ("ONVIF_URL", "onvif_url"),
        ] {
            assert_eq!(monitor.field(column), Some(field));
        }
        assert_eq!(find("setting").unwrap().column("name"), Some("Name"));
    }

    /// A misspelt field in a list would hide the value for ever, in silence.
    #[test]
    fn every_listed_field_is_a_field() {
        for kind in KINDS.iter() {
            let known: Vec<&str> = kind.columns.iter().map(|(_, f)| f.as_str()).collect();
            for field in [kind.plain, kind.address, kind.ignore, kind.summary].concat() {
                assert!(known.contains(&field), "{}: {field}", kind.name);
            }
            match kind.label {
                Label::None => {}
                Label::Own(field) => assert!(known.contains(&field), "{}", kind.name),
                Label::Joined(parts) => {
                    for (field, other) in parts {
                        assert!(known.contains(field), "{}: {field}", kind.name);
                        assert!(find(other).is_some(), "{}: {other}", kind.name);
                    }
                }
            }
        }
    }

    /// Nothing named like a secret is on a list, whatever table it is in.
    #[test]
    fn no_secret_looking_field_is_shown() {
        for kind in KINDS.iter() {
            for field in [kind.plain, kind.address].concat() {
                for word in [
                    "pass",
                    "token",
                    "secret",
                    "key_string",
                    "command",
                    "cmd",
                    "params",
                ] {
                    assert!(!field.contains(word), "{}: {field}", kind.name);
                }
            }
        }
    }
}
