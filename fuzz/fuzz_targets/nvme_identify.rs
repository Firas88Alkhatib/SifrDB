//! The NVMe Identify decoders (controller, namespace, active namespace list) on an arbitrary page: what they accept
//! satisfies the checks they document.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nvme_core::identify::{IdController, IdNamespace, active_namespaces};
use sifrdb_fuzz::{Reader, pages};

fuzz_target!(|data: &[u8]| {
    let page = pages(&mut Reader::new(data), 1);
    if let Ok(c) = IdController::parse(&page) {
        assert!(c.nn >= 1);
        let _ = c.max_transfer(4096);
    }
    if let Ok(ns) = IdNamespace::parse(&page) {
        assert!(ns.nsze >= 1 && ns.nuse <= ns.ncap && ns.ncap <= ns.nsze && ns.format <= ns.nlbaf);
        assert!((512..=4096).contains(&ns.block_size()));
        assert_eq!(u128::from(ns.bytes()), u128::from(ns.nsze) << ns.lbads);
    }
    if let Ok(ids) = active_namespaces(&page) {
        let ids: Vec<u32> = ids.collect();
        assert!(ids.len() <= 1024 && ids.windows(2).all(|w| w[0] < w[1]) && !ids.contains(&0));
    }
    assert!(IdController::parse(&page[..4095]).is_err() && IdNamespace::parse(&page[..100]).is_err());
});
