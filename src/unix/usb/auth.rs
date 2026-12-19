use crate::{
    config::Host,
    crypto,
    protocol::{Packet, id},
};
use anyhow::{Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};

pub(super) const AUTH: u32 = id(b"AUTH");
unsafe extern "C" {
    fn altdb_usb_verify(key: *const u8, len: usize, token: *const u8, signature: *const u8) -> i32;
}
pub(super) fn verify(hosts: &[Host], token: &[u8; 20], response: &Packet) -> Result<String> {
    ensure!(
        response.command == AUTH
            && response.arg0 == 2
            && response.arg1 == 0
            && response.data.len() == 256,
        "expected ADB signature"
    );
    for host in hosts {
        let key = STANDARD.decode(&host.public_key)?;
        if unsafe {
            altdb_usb_verify(
                key.as_ptr(),
                key.len(),
                token.as_ptr(),
                response.data.as_ptr(),
            )
        } == 1
        {
            ensure!(
                crypto::host_key(&host.public_key)?.0 == host.fingerprint,
                "host identity mismatch"
            );
            return Ok(host.fingerprint.clone());
        }
    }
    bail!("unknown USB host")
}
