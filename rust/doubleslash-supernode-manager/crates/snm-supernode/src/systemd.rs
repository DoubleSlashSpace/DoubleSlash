use snm_core::Defaults;
use snm_transport::shell_escape;

use crate::layout::{InstanceLayout, NetworkEnv};

pub const UNIT_TEMPLATE_NAME: &str = "doubleslash-supernode@.service";
const UNIT_DROPIN_FILENAME: &str = "override.conf";

/// Shared templated unit — no per-instance ports or data dir (those live in drop-ins).
///
/// The sandbox leaves the node able to write only under `data_root`, which is
/// where it keeps everything (identity, peers, portal assets, access grants,
/// and the endpoint mailbox). Its ports are unprivileged, so it needs no capabilities.
/// `AF_NETLINK` stays allowed for interface address discovery.
pub fn render_unit_template(layout: &InstanceLayout, defaults: &Defaults) -> String {
    format!(
        r#"[Unit]
Description=DoubleSlash Supernode (%i)
After=network.target

[Service]
User={user}
ExecStart={exec_start}
Restart=on-failure
LimitNOFILE=65536

NoNewPrivileges=true
CapabilityBoundingSet=
AmbientCapabilities=
ProtectSystem=strict
ReadWritePaths={data_root}
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
ProtectControlGroups=true
ProtectClock=true
ProtectHostname=true
RestrictSUIDSGID=true
RestrictRealtime=true
RestrictNamespaces=true
LockPersonality=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
SystemCallArchitectures=native

[Install]
WantedBy=multi-user.target
"#,
        user = layout.service_user,
        exec_start = shell_escape(&layout.current_binary_link),
        data_root = shell_escape(&defaults.data_root),
    )
}

/// Per-instance override: data dir and public relay ticket host.
/// Ports and access mode live in `supernode.toml`.
pub fn render_unit_dropin(layout: &InstanceLayout, network: &NetworkEnv) -> String {
    let lines = [
        "[Service]".to_owned(),
        format!(
            "Environment=DOUBLESLASH_HOME={}",
            shell_escape(&layout.data_dir)
        ),
        format!(
            "Environment=supernode_host={}",
            shell_escape(&network.public_host)
        ),
        format!("Environment=supernode_port={}", network.relay_port),
        format!("Environment=supernode_signaling_port={}", network.ws_port),
    ];
    format!("{}\n", lines.join("\n"))
}

pub fn unit_template_path() -> &'static str {
    "/etc/systemd/system/doubleslash-supernode@.service"
}

pub fn unit_dropin_path(instance_id: &str) -> String {
    format!(
        "/etc/systemd/system/doubleslash-supernode@{instance_id}.service.d/{UNIT_DROPIN_FILENAME}"
    )
}

pub fn unit_dropin_dir(instance_id: &str) -> String {
    format!("/etc/systemd/system/doubleslash-supernode@{instance_id}.service.d")
}

#[cfg(test)]
mod tests {
    use snm_core::Defaults;

    use crate::layout::{InstanceLayout, NetworkEnv};

    use super::{render_unit_dropin, render_unit_template};

    fn sample_layout() -> InstanceLayout {
        InstanceLayout {
            instance_id: "a".into(),
            unit_name: "doubleslash-supernode@a.service".into(),
            data_dir: "/var/lib/doubleslash/a".into(),
            binary_dir: "/opt/doubleslash/bin".into(),
            versioned_binary: "/opt/doubleslash/bin/doubleslash-supernode-1.0.0".into(),
            current_binary_link: "/opt/doubleslash/bin/current".into(),
            manifest_path: "/var/lib/doubleslash/a/supernode.toml".into(),
            service_user: "doubleslash".into(),
        }
    }

    fn sample_network() -> NetworkEnv {
        NetworkEnv {
            relay_port: 3478,
            ws_port: 34935,
            public_host: "edge1.example.net".into(),
            access_mode: "open".into(),
        }
    }

    #[test]
    fn template_is_generic_without_instance_env() {
        let unit = render_unit_template(&sample_layout(), &Defaults::default());
        assert!(unit.contains("ExecStart=/opt/doubleslash/bin/current"));
        assert!(unit.contains("User=doubleslash"));
        assert!(!unit.contains("DOUBLESLASH_HOME"));
        assert!(!unit.contains("supernode_port"));
    }

    #[test]
    fn template_sandboxes_the_node_to_its_data_root() {
        let defaults = Defaults {
            data_root: "/var/lib/conquerd".into(),
            ..Defaults::default()
        };
        let unit = render_unit_template(&sample_layout(), &defaults);
        assert!(unit.contains("ProtectSystem=strict\n"));
        assert!(unit.contains("ReadWritePaths=/var/lib/conquerd\n"));
        assert!(unit.contains("NoNewPrivileges=true\n"));
        assert!(unit.contains("CapabilityBoundingSet=\n"));
    }

    #[test]
    fn dropin_carries_home_public_host_and_ports() {
        let dropin = render_unit_dropin(&sample_layout(), &sample_network());
        assert!(dropin.contains("Environment=DOUBLESLASH_HOME=/var/lib/doubleslash/a"));
        assert!(dropin.contains("Environment=supernode_host=edge1.example.net"));
        assert!(dropin.contains("Environment=supernode_port=3478"));
        assert!(dropin.contains("Environment=supernode_signaling_port=34935"));
        assert!(!dropin.contains("supernode_web_port"));
    }

    #[test]
    fn two_instances_get_distinct_dropin_paths() {
        assert_ne!(super::unit_dropin_path("a"), super::unit_dropin_path("b"));
    }
}
