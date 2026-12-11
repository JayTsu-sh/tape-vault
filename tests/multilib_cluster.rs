use std::collections::HashMap;
use std::net::TcpListener;

fn service_addresses() -> (HashMap<u64, String>, HashMap<u64, TcpListener>) {
    let mut addresses = HashMap::new();
    let mut reserved = HashMap::new();
    for id in 1..=3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        addresses.insert(id, listener.local_addr().unwrap().to_string());
        reserved.insert(id, listener);
    }
    (addresses, reserved)
}

#[test]
fn service_addresses_stay_reserved_until_handoff() {
    let (http, mut http_reserved) = service_addresses();
    for address in http.values() {
        assert!(TcpListener::bind(address).is_err());
    }
    drop(http_reserved.remove(&1));
    assert!(TcpListener::bind(&http[&1]).is_ok());
}
