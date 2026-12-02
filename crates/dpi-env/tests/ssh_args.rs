// `sshArguments`, mirroring `packages/env/src/ssh.ts`. Pure construction.

use dpi_env::ssh::{SshTarget, ssh_arguments};

fn target() -> SshTarget {
    SshTarget {
        host: "example.com".into(),
        user: None,
        port: None,
        identity_file: None,
        known_hosts_file: "/kh".into(),
        host_key_alias: "dpi-env-x".into(),
        ssh: None,
        config_file: None,
    }
}

#[test]
fn base_arguments() {
    let args = ssh_arguments(&target(), true, "/kh").unwrap();
    // structure: -T -a -x, options, -- host
    assert!(args.contains(&"-T".to_string()));
    assert!(args.contains(&"-a".to_string()));
    assert!(args.contains(&"-x".to_string()));
    assert!(args.contains(&"-o".to_string()));
    assert!(args.contains(&"BatchMode=yes".to_string()));
    assert!(args.contains(&"ClearAllForwardings=yes".to_string()));
    assert!(args.contains(&"ForwardAgent=no".to_string()));
    assert!(args.contains(&"ForwardX11=no".to_string()));
    assert!(args.contains(&"ControlMaster=no".to_string()));
    assert!(args.contains(&"ControlPath=none".to_string()));
    assert!(args.contains(&"RemoteCommand=none".to_string()));
    assert!(args.contains(&"PermitLocalCommand=no".to_string()));
    assert!(args.contains(&"SendEnv=-*".to_string()));
    assert!(args.contains(&"ConnectTimeout=15".to_string()));
    assert!(args.contains(&"ServerAliveInterval=15".to_string()));
    assert!(args.contains(&"StrictHostKeyChecking=yes".to_string()));
    assert!(args.contains(&"GlobalKnownHostsFile=none".to_string()));
    assert!(args.contains(&"HashKnownHosts=no".to_string()));
    assert!(args.contains(&"HostKeyAlias=dpi-env-x".to_string()));
    assert!(args.contains(&"UserKnownHostsFile=\"/kh\"".to_string()));
    assert_eq!(args.last().map(|s| s.as_str()), Some("example.com"));
    assert!(args.iter().any(|a| a == "--"));
}

#[test]
fn accept_new_when_not_strict() {
    let args = ssh_arguments(&target(), false, "/kh").unwrap();
    assert!(args.contains(&"StrictHostKeyChecking=accept-new".to_string()));
}

#[test]
fn user_port_identity_config() {
    let mut t = target();
    t.user = Some("bob".into());
    t.port = Some(2222);
    t.identity_file = Some("/key".into());
    t.config_file = Some("/cfg".into());
    let args = ssh_arguments(&t, true, "/kh").unwrap();
    assert!(args.windows(2).any(|w| w == ["-l", "bob"]));
    assert!(args.windows(2).any(|w| w == ["-p", "2222"]));
    assert!(args.contains(&"IdentityFile=\"/key\"".to_string()));
    assert!(args.contains(&"IdentitiesOnly=yes".to_string()));
    assert!(args.windows(2).any(|w| w == ["-F", "/cfg"]));
}

#[test]
fn percent_in_known_hosts_quoted() {
    let args = ssh_arguments(&target(), true, "/a%b").unwrap();
    assert!(args.contains(&"UserKnownHostsFile=\"/a%%b\"".to_string()));
}

#[test]
fn rejects_invalid_host_alias_port() {
    let mut t = target();
    t.host = "".into();
    assert!(ssh_arguments(&t, true, "/kh").is_err());
    let mut t = target();
    t.host = "-oProxy".into();
    assert!(ssh_arguments(&t, true, "/kh").is_err());
    let mut t = target();
    t.port = Some(0);
    assert!(ssh_arguments(&t, true, "/kh").is_err());
    let mut t = target();
    t.user = Some("a b".into());
    assert!(ssh_arguments(&t, true, "/kh").is_err());
    let mut t = target();
    t.host_key_alias = "".into();
    assert!(ssh_arguments(&t, true, "/kh").is_err());
}
