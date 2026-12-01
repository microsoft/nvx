use super::*;

#[test]
fn take_refuses_a_name_that_is_not_a_network_option() {
    let mut options = NetworkOptions::default();
    assert_eq!(
        options.take("--memory", "512"),
        Err("--memory is not a network option".to_owned())
    );
    assert_eq!(options, NetworkOptions::default());
}

#[test]
fn take_takes_a_network_option() {
    let mut options = NetworkOptions::default();
    options.take("--network-egress", "deny").unwrap();
    options.take("--host-loopback-forward", "8080").unwrap();
    assert_eq!(options.network_egress, Some("deny"));
    assert_eq!(options.host_loopback_forward, ["8080"]);
}
