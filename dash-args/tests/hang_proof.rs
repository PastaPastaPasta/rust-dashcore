//! A process that does not end, for the Windows run's watch.

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

extern "C" fn planted_exit_sleep() {
    std::thread::sleep(std::time::Duration::from_secs(3600));
}

#[test]
fn planted_hang() {
    for _ in 0..400 {
        std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_secs(3600)));
    }
    assert_eq!(unsafe { atexit(planted_exit_sleep) }, 0);
}

#[test]
fn other_must_not_run() {
    panic!("the filter was dropped");
}

#[test]
fn planted_crash() {
    for _ in 0..40 {
        std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_secs(3600)));
    }
    let at = std::hint::black_box(8usize) as *const u64;
    println!("{}", unsafe { at.read_volatile() });
}
