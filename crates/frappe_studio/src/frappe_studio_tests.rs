use std::fs as std_fs;
use std::path::Path;

use fs::FakeFs;
use gpui::{AppContext as _, BorrowAppContext as _, Entity, TestAppContext};
use project::Project;
use settings::{Settings as _, SettingsStore};
use workspace::{Workspace, dock::Panel as _};

use crate::{
    DashboardDrawerTarget, DashboardNavigation, DashboardTab, FrappeStudioDashboard,
    FrappeStudioModal, FrappeStudioPanel, FrappeStudioSettings, StudioModalKind, StudioStore,
    open_dashboard_with, shorten_branch, shorten_version,
};

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
    });
}

fn create_fixture_bench(root: &Path, name: &str) -> std::path::PathBuf {
    let bench = root.join(name);
    std_fs::create_dir_all(bench.join("sites/demo.localhost")).unwrap();
    std_fs::create_dir_all(bench.join("apps/frappe/frappe")).unwrap();
    std_fs::create_dir_all(bench.join("apps/frappe/.git")).unwrap();
    std_fs::create_dir_all(bench.join("env/bin")).unwrap();
    std_fs::write(bench.join("env/bin/python"), "").unwrap();
    std_fs::write(
        bench.join("apps/frappe/.git/HEAD"),
        "ref: refs/heads/version-16\n",
    )
    .unwrap();
    std_fs::write(
        bench.join("apps/frappe/frappe/__init__.py"),
        "__version__ = '16.1.0'\n",
    )
    .unwrap();
    std_fs::write(bench.join("sites/apps.txt"), "frappe\n").unwrap();
    std_fs::write(
        bench.join("sites/common_site_config.json"),
        r#"{"webserver_port": 8005, "socketio_port": 9005, "redis_queue": "redis://127.0.0.1:11005", "redis_cache": "redis://127.0.0.1:13005", "dns_multitenant": true}"#,
    )
    .unwrap();
    std_fs::write(
        bench.join("sites/demo.localhost/site_config.json"),
        r#"{"developer_mode": 1}"#,
    )
    .unwrap();
    std_fs::write(
        bench.join("Procfile"),
        "redis_cache: redis-server config/redis_cache.conf\nweb: bench serve --port 8005\n",
    )
    .unwrap();
    bench
}

#[gpui::test]
async fn panel_discovers_benches_and_deep_links_dashboard(cx: &mut TestAppContext) {
    init_test(cx);

    let temp = tempfile::tempdir().unwrap();
    let bench_path = create_fixture_bench(temp.path(), "erp-bench");
    let data_dir = temp.path().join("studio-data");

    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    &serde_json::json!({
                        "frappe_studio": {
                            "scan_roots": [temp.path().to_string_lossy()]
                        }
                    })
                    .to_string(),
                    cx,
                )
                .unwrap();
        });
    });

    let fake_fs = FakeFs::new(cx.executor());
    let project = Project::test(fake_fs, [], cx).await;
    let mut created_workspace: Option<Entity<Workspace>> = None;
    let mut created_store: Option<Entity<StudioStore>> = None;

    let (panel, cx) = cx.add_window_view(|window, cx| {
        let workspace = cx.new(|cx| Workspace::test_new(project.clone(), window, cx));
        let store = cx.new(|cx| StudioStore::new(project.clone(), Some(data_dir.clone()), cx));
        created_workspace = Some(workspace.clone());
        created_store = Some(store.clone());
        FrappeStudioPanel::new(workspace.downgrade(), store, window, cx)
    });

    let workspace = created_workspace.unwrap();
    let store = created_store.unwrap();

    panel.update_in(cx, |panel, window, cx| {
        panel.set_active(true, window, cx);
    });
    cx.run_until_parked();

    store.read_with(cx, |store, _| {
        assert_eq!(store.benches.len(), 1);
        assert_eq!(store.benches[0].name, "erp-bench");
        assert_eq!(store.benches[0].sites.len(), 1);
        assert_eq!(store.benches[0].sites[0].name, "demo.localhost");
        assert!(store.health.is_some());
    });

    workspace.update_in(cx, |workspace, window, cx| {
        FrappeStudioModal::open(
            workspace,
            store.clone(),
            Some(bench_path.clone()),
            StudioModalKind::NewSite,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace.active_item_as::<FrappeStudioDashboard>(cx).is_none(),
            "opening a modal directly must not open the full dashboard tab"
        );
        let active_modal = workspace
            .active_modal::<FrappeStudioModal>(cx)
            .expect("expected FrappeStudioModal to be active");
        assert_eq!(active_modal.read(cx).kind(), &StudioModalKind::NewSite);
    });

    let dashboard: Entity<FrappeStudioDashboard> = workspace.update_in(cx, |workspace, window, cx| {
        open_dashboard_with(
            workspace,
            store.clone(),
            DashboardNavigation {
                bench_path: Some(bench_path.clone()),
                tab: Some(DashboardTab::Config),
                drawer: Some(DashboardDrawerTarget::NewSite),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();

    dashboard.update(cx, |dashboard, cx| {
        assert_eq!(dashboard.active_tab(), DashboardTab::Config);
        dashboard.set_active_tab(DashboardTab::Apps, cx);
        assert_eq!(dashboard.active_tab(), DashboardTab::Apps);
    });

    store.update(cx, |store, cx| {
        store.setup_debugger_action(bench_path.clone(), cx);
    });
    cx.run_until_parked();

    let debug_json = bench_path.join(".zed/debug.json");
    assert!(debug_json.is_file(), "expected .zed/debug.json to be written");
    let debug_content = std_fs::read_to_string(&debug_json).unwrap();
    assert!(debug_content.contains("Frappe: Debug erp-bench"));
    assert!(debug_content.contains("8005"));
}

#[gpui::test]
async fn settings_and_format_helpers_work(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        let defaults = FrappeStudioSettings::get_global(cx);
        assert_eq!(defaults.scan_roots, vec!["~/frappe-benches".to_string()]);
        assert!(defaults.manual_benches.is_empty());
        assert!(defaults.node_overrides.is_empty());
    });

    assert_eq!(shorten_branch("version-16"), "v16");
    assert_eq!(shorten_branch("develop"), "develop");
    assert_eq!(shorten_version("Redis server v=7.0.15 sha=0000"), "7.0.15");
    assert_eq!(shorten_version("Python 3.12.3"), "3.12.3");

    let temp = tempfile::tempdir().unwrap();
    let fake_fs = FakeFs::new(cx.executor());
    let project = Project::test(fake_fs, [], cx).await;
    let store = cx.new(|cx| StudioStore::new(project, Some(temp.path().join("data")), cx));
    store.update(cx, |store, cx| {
        store.save_db_password(Some("root".to_string()), "secret123".to_string(), cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |store, _| {
        assert!(store.has_saved_db_password);
    });
    store.update(cx, |store, cx| {
        store.clear_db_password(cx);
    });
    cx.run_until_parked();
    store.read_with(cx, |store, _| {
        assert!(!store.has_saved_db_password);
    });
}
