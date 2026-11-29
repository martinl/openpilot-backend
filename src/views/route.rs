use crate::loco_rs::prelude::*;

use crate::controllers::{
    stats::ServerUsage,
    useradmin::{CloudlogsTemplate, MasterTemplate, UlogText},
};

pub fn admin_route(v: impl ViewRenderer, template: MasterTemplate) -> Result<impl IntoResponse> {
    // Render the view with the template
    format::render().view(&v, "useradmin/template.html", template)
}

pub fn admin_cloudlogs(
    v: impl ViewRenderer,
    template: CloudlogsTemplate,
) -> Result<impl IntoResponse> {
    // Render the cloudlog.html view with an empty context
    format::render().view(&v, "useradmin/cloudlog.html", template)
}

pub fn admin_segment_ulog(v: impl ViewRenderer, data: UlogText) -> Result<impl IntoResponse> {
    // Render the view with the template
    format::render().view(&v, "useradmin/ulog.html", data)
}

pub fn server_usage(v: impl ViewRenderer, data: ServerUsage) -> Result<impl IntoResponse> {
    // Render the server usage view with the provided data
    format::render().view(&v, "stats/server_usage.html", data)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn route_views_render_real_tera_templates() {
        let tera = TeraView::build().expect("assets/views should load");

        let route_resp = admin_route(tera.clone(), MasterTemplate::default())
            .unwrap()
            .into_response();
        assert_eq!(route_resp.status(), StatusCode::OK);

        let populated_resp = admin_route(
            tera.clone(),
            MasterTemplate {
                api_host: "https://api.example.com".into(),
                ws_host: "wss://api.example.com/ws".into(),
                frontend_url: "https://connect.example.com".into(),
                distance_unit: "km".into(),
                onebox: "0123456789abcdef".into(),
                dongle_id: "0123456789abcdef".into(),
                device_online: Some(true),
                users: None,
                devices: Some(crate::controllers::useradmin::DevicesTemplate {
                    defined: true,
                    devices: vec![crate::models::_entities::devices::Model::default()],
                }),
                routes: Some(crate::controllers::useradmin::RoutesTemplate {
                    defined: true,
                    routes: vec![crate::models::_entities::routes::Model::default()],
                }),
                segments: Some(crate::controllers::useradmin::SegmentsTemplate {
                    defined: true,
                    segments: vec![crate::models::_entities::segments::Model::default()],
                }),
                bootlogs: Some(crate::controllers::useradmin::BootlogsTemplate {
                    defined: true,
                    bootlogs: vec![crate::models::_entities::bootlogs::Model {
                        created_at: chrono::NaiveDateTime::default(),
                        updated_at: chrono::NaiveDateTime::default(),
                        dongle_id: "0123456789abcdef".into(),
                        bootlog_url: "https://api.example.com/boot.zst".into(),
                        unlog_url: "/qlog?url=x".into(),
                        date_time: "2026-11-28".into(),
                    }],
                }),
                cloudlogs: Some(CloudlogsTemplate {
                    defined: true,
                    cloudlogs: HashMap::from([(
                        "master".into(),
                        HashMap::from([("selfdrived".into(), 3usize)]),
                    )]),
                }),
            },
        )
        .unwrap()
        .into_response();
        assert_eq!(populated_resp.status(), StatusCode::OK);

        let cloud_resp = admin_cloudlogs(
            tera.clone(),
            CloudlogsTemplate {
                defined: true,
                cloudlogs: HashMap::new(),
            },
        )
        .unwrap()
        .into_response();
        assert_eq!(cloud_resp.status(), StatusCode::OK);

        let ulog_resp = admin_segment_ulog(
            tera.clone(),
            UlogText {
                text: "sample log".into(),
                events: vec!["initData".into()],
                selected_event: None,
            },
        )
        .unwrap()
        .into_response();
        assert_eq!(ulog_resp.status(), StatusCode::OK);

        let usage_resp = server_usage(
            tera,
            ServerUsage {
                time: "2026-11-28T00:00:00Z".into(),
                distance_unit: "km".into(),
                disk_usage: vec![crate::controllers::stats::DiskSpace {
                    name: "kvstore-minikeyvalue-0".into(),
                    total: 107_374_182_400,
                    used: 21_474_836_480,
                    free: 85_899_345_920,
                }],
                devices: crate::controllers::stats::Devices {
                    online: 0,
                    total: 0,
                    active: crate::controllers::stats::Active {
                        daily: 0,
                        weekly: 0,
                        monthly: 0,
                        quarterly: 0,
                    },
                },
                drive_stats: crate::controllers::stats::DriveStats {
                    total_miles: 120,
                    total_drives: 5,
                },
                miles_over_time: vec![crate::controllers::stats::TimeSeriesPoint {
                    date: "2026-11-28".into(),
                    miles: 120,
                }],
                daily_miles_over_time: vec![],
                devices_over_time: vec![],
                daily_devices_over_time: vec![],
            },
        )
        .unwrap()
        .into_response();
        assert_eq!(usage_resp.status(), StatusCode::OK);
    }
}
