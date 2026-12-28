//! Windows' judgement of a server's certificate, without letting it use the network.
//!
//! To judge one, Windows would fetch what it misses (an issuer, a list of withdrawn certificates)
//! from addresses the certificate itself names. It would do so past the chosen network and its
//! proxy, and hold up the thread meanwhile. So it is told to use only what this PC has.

use std::ffi::c_void;
use std::io;
use std::ptr::{self, NonNull};

use windows_sys::Win32::Foundation::{FILETIME, TRUE};
use windows_sys::Win32::Security::Cryptography::{
    AUTHTYPE_SERVER, CERT_CHAIN_CACHE_END_CERT, CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL,
    CERT_CHAIN_CONTEXT, CERT_CHAIN_DISABLE_AIA, CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE,
    CERT_CHAIN_PARA, CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS, CERT_CHAIN_POLICY_PARA,
    CERT_CHAIN_POLICY_SSL, CERT_CHAIN_POLICY_STATUS, CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY,
    CERT_CHAIN_REVOCATION_CHECK_END_CERT, CERT_CONTEXT, CERT_OCSP_RESPONSE_PROP_ID,
    CERT_SET_PROPERTY_IGNORE_PERSIST_ERROR_FLAG, CERT_STORE_ADD_ALWAYS,
    CERT_STORE_DEFER_CLOSE_UNTIL_LAST_FREE_FLAG, CERT_STORE_PROV_MEMORY,
    CERT_TRUST_IS_OFFLINE_REVOCATION, CERT_TRUST_IS_PARTIAL_CHAIN, CERT_TRUST_IS_UNTRUSTED_ROOT,
    CERT_TRUST_REVOCATION_STATUS_UNKNOWN, CRYPT_INTEGER_BLOB, CertAddEncodedCertificateToStore,
    CertCloseStore, CertFreeCertificateChain, CertFreeCertificateContext, CertGetCertificateChain,
    CertOpenStore, CertSetCertificateContextProperty, CertVerifyCertificateChainPolicy,
    HCERTCHAINENGINE, HTTPSPolicyCallbackData, USAGE_MATCH_TYPE_AND, X509_ASN_ENCODING,
    szOID_PKIX_KP_SERVER_AUTH,
};

const FLAGS: u32 = CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL
    | CERT_CHAIN_DISABLE_AIA
    | CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE
    | CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY
    // Only the server's own, as browsers do.
    | CERT_CHAIN_REVOCATION_CHECK_END_CERT
    | CERT_CHAIN_CACHE_END_CERT;

/// What a server showed.
pub struct Shown<'a> {
    pub certificate: &'a [u8],
    pub others: Vec<&'a [u8]>,
    /// Its issuer's word that it isn't withdrawn. May be empty.
    pub ocsp: &'a [u8],
}

pub struct Verdict {
    /// Windows' code, 0 if all is well.
    pub code: i32,
    /// The only thing wrong is that this PC doesn't know who stands behind it. Not so for one that
    /// is distrusted here.
    pub only_unknown: bool,
}

/// `at` is in seconds since 1970.
pub fn judge(shown: &Shown<'_>, name: &str, at: u64) -> io::Result<Verdict> {
    judge_with(ptr::null_mut(), shown, name, at)
}

fn judge_with(
    engine: HCERTCHAINENGINE,
    shown: &Shown<'_>,
    name: &str,
    at: u64,
) -> io::Result<Verdict> {
    let store = Store::new()?;
    let certificate = store.add(shown.certificate)?;
    for other in &shown.others {
        store.add(other)?;
    }
    if !shown.ocsp.is_empty() {
        certificate.set_ocsp(shown.ocsp)?;
    }
    let chain = Chain::build(engine, &store, &certificate, at)?;
    let unknown = CERT_TRUST_IS_PARTIAL_CHAIN | CERT_TRUST_IS_UNTRUSTED_ROOT;
    let harmless = CERT_TRUST_REVOCATION_STATUS_UNKNOWN | CERT_TRUST_IS_OFFLINE_REVOCATION;
    // SAFETY: a chain Windows made, which it keeps until the chain is dropped.
    let wrong = unsafe { chain.0.as_ref() }.TrustStatus.dwErrorStatus;
    Ok(Verdict {
        code: chain.is_for(name)?,
        only_unknown: wrong & unknown != 0 && wrong & !(unknown | harmless) == 0,
    })
}

fn length(data: &[u8]) -> io::Result<u32> {
    let too_long = |_| io::Error::other("a certificate over 4 GB");
    data.len().try_into().map_err(too_long)
}

/// A list of certificates in memory. It stays until the last certificate from it is let go of.
struct Store(NonNull<c_void>);

impl Store {
    fn new() -> io::Result<Self> {
        let flags = CERT_STORE_DEFER_CLOSE_UNTIL_LAST_FREE_FLAG;
        // SAFETY: a store in memory takes no further arguments.
        let store = unsafe { CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, flags, ptr::null()) };
        NonNull::new(store)
            .map(Self)
            .ok_or_else(io::Error::last_os_error)
    }

    fn add(&self, der: &[u8]) -> io::Result<Certificate> {
        let mut added: *mut CERT_CONTEXT = ptr::null_mut();
        // SAFETY: the store is open, `der` is readable for the length given, and `added` writable.
        let done = unsafe {
            CertAddEncodedCertificateToStore(
                self.0.as_ptr(),
                X509_ASN_ENCODING,
                der.as_ptr(),
                length(der)?,
                CERT_STORE_ADD_ALWAYS,
                &mut added,
            )
        };
        match NonNull::new(added) {
            Some(added) if done == TRUE => Ok(Certificate(added)),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: opened in `new`, and closed once.
        unsafe { CertCloseStore(self.0.as_ptr(), 0) };
    }
}

struct Certificate(NonNull<CERT_CONTEXT>);

impl Certificate {
    fn set_ocsp(&self, ocsp: &[u8]) -> io::Result<()> {
        let blob = CRYPT_INTEGER_BLOB {
            cbData: length(ocsp)?,
            pbData: ocsp.as_ptr().cast_mut(),
        };
        // SAFETY: this property takes such a blob. Windows copies it, and doesn't write to it.
        let done = unsafe {
            CertSetCertificateContextProperty(
                self.0.as_ptr(),
                CERT_OCSP_RESPONSE_PROP_ID,
                CERT_SET_PROPERTY_IGNORE_PERSIST_ERROR_FLAG,
                ptr::from_ref(&blob).cast(),
            )
        };
        if done == TRUE {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: from `Store::add`, and let go of once.
        unsafe { CertFreeCertificateContext(self.0.as_ptr()) };
    }
}

struct Chain(NonNull<CERT_CHAIN_CONTEXT>);

impl Chain {
    fn build(
        engine: HCERTCHAINENGINE,
        store: &Store,
        certificate: &Certificate,
        at: u64,
    ) -> io::Result<Self> {
        // It has to be for servers.
        let mut usages = [szOID_PKIX_KP_SERVER_AUTH.cast_mut()];
        let mut wanted = CERT_CHAIN_PARA {
            cbSize: size_of::<CERT_CHAIN_PARA>() as u32,
            ..Default::default()
        };
        wanted.RequestedUsage.dwType = USAGE_MATCH_TYPE_AND;
        wanted.RequestedUsage.Usage.cUsageIdentifier = 1;
        wanted.RequestedUsage.Usage.rgpszUsageIdentifier = usages.as_mut_ptr();
        // In steps of 100 ns since 1601.
        let time = at.saturating_add(11_644_473_600).saturating_mul(10_000_000);
        let time = FILETIME {
            dwLowDateTime: time as u32,
            dwHighDateTime: (time >> 32) as u32,
        };
        let mut chain = ptr::null_mut();
        // SAFETY: all it is given is alive for the call, `wanted` with its true size.
        let done = unsafe {
            CertGetCertificateChain(
                engine,
                certificate.0.as_ptr(),
                &time,
                store.0.as_ptr(),
                &wanted,
                FLAGS,
                ptr::null(),
                &mut chain,
            )
        };
        match NonNull::new(chain) {
            Some(chain) if done == TRUE => Ok(Self(chain)),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Windows' code for whether a server of that name may show this.
    fn is_for(&self, name: &str) -> io::Result<i32> {
        let mut name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut https = HTTPSPolicyCallbackData {
            dwAuthType: AUTHTYPE_SERVER,
            pwszServerName: name.as_mut_ptr(),
            ..Default::default()
        };
        https.Anonymous.cbSize = size_of::<HTTPSPolicyCallbackData>() as u32;
        let policy = CERT_CHAIN_POLICY_PARA {
            cbSize: size_of::<CERT_CHAIN_POLICY_PARA>() as u32,
            // Whether it was withdrawn is mostly not known here. Browsers go on then too.
            dwFlags: CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS,
            pvExtraPolicyPara: ptr::from_mut(&mut https).cast(),
        };
        let mut status = CERT_CHAIN_POLICY_STATUS {
            cbSize: size_of::<CERT_CHAIN_POLICY_STATUS>() as u32,
            ..Default::default()
        };
        // SAFETY: the chain is Windows' own, and this policy takes just these structures, which are
        // alive for the call as is the name.
        let done = unsafe {
            CertVerifyCertificateChainPolicy(
                CERT_CHAIN_POLICY_SSL,
                self.0.as_ptr(),
                &policy,
                &mut status,
            )
        };
        if done != TRUE {
            return Err(io::Error::last_os_error());
        }
        Ok(status.dwError as i32)
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        // SAFETY: from `build`, and let go of once.
        unsafe { CertFreeCertificateChain(self.0.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{
        CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_UNTRUSTEDROOT,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CERT_CHAIN_ENGINE_CONFIG, CertCreateCertificateChainEngine, CertFreeCertificateChainEngine,
    };

    /// As if this PC trusted `root` and nothing else. Nothing is installed.
    fn judge_trusting(root: &[u8], shown: &Shown<'_>, name: &str, at: u64) -> Verdict {
        let roots = Store::new().unwrap();
        roots.add(root).unwrap();
        let config = CERT_CHAIN_ENGINE_CONFIG {
            cbSize: size_of::<CERT_CHAIN_ENGINE_CONFIG>() as u32,
            hExclusiveRoot: roots.0.as_ptr(),
            ..Default::default()
        };
        let mut engine = ptr::null_mut();
        // SAFETY: the configuration and its store are alive, and `engine` is writable.
        let made = unsafe { CertCreateCertificateChainEngine(&config, &mut engine) };
        assert_eq!(made, TRUE, "{}", io::Error::last_os_error());
        let verdict = judge_with(engine, shown, name, at).unwrap();
        // SAFETY: made above, and no longer used.
        unsafe { CertFreeCertificateChainEngine(engine) };
        verdict
    }

    #[test]
    fn a_good_certificate_passes_and_each_fault_is_told_apart() {
        let shown = Shown {
            certificate: include_bytes!("../../tests/certs/server.der"),
            others: vec![],
            ocsp: &[],
        };
        let ca = include_bytes!("../../tests/certs/ca.der");
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        assert_eq!(judge_trusting(ca, &shown, "localhost", now).code, 0);
        assert_eq!(judge_trusting(ca, &shown, "127.0.0.1", now).code, 0);
        let other = judge_trusting(ca, &shown, "other.test", now);
        assert_eq!(other.code, CERT_E_CN_NO_MATCH);
        assert!(!other.only_unknown);
        let late = judge_trusting(ca, &shown, "localhost", now + 200 * 366 * 24 * 3600);
        assert_eq!(late.code, CERT_E_EXPIRED);
        assert!(!late.only_unknown);

        // Without its signer among the trusted.
        let unknown = judge(&shown, "localhost", now).unwrap();
        assert_ne!(unknown.code, 0);
        assert!(unknown.only_unknown);
        let with_ca = Shown {
            others: vec![ca],
            ..shown
        };
        let unknown = judge(&with_ca, "localhost", now).unwrap();
        assert_eq!(unknown.code, CERT_E_UNTRUSTEDROOT);
        assert!(unknown.only_unknown);
        // Unknown and out of date is two faults.
        let late = judge(&with_ca, "localhost", now + 200 * 366 * 24 * 3600).unwrap();
        assert!(late.code != 0 && !late.only_unknown);

        let broken = Shown {
            certificate: b"no certificate",
            ..with_ca
        };
        assert!(judge(&broken, "localhost", now).is_err());
    }
}
