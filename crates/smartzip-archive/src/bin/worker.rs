fn main() {
    // 7-Zip's ZIP password path may use the C character locale. Initialize
    // it only in this isolated process, before starting the protocol thread.
    #[cfg(unix)]
    unsafe {
        if libc::setlocale(libc::LC_CTYPE, c"C.UTF-8".as_ptr()).is_null()
            && libc::setlocale(libc::LC_CTYPE, c"en_US.UTF-8".as_ptr()).is_null()
        {
            libc::setlocale(libc::LC_CTYPE, c"".as_ptr());
        }
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::getppid() == 1 {
            std::process::exit(1);
        }
    }
    let result = if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--write")
    {
        smartzip_archive::write::run()
    } else {
        smartzip_archive::worker::run()
    };
    if let Err(error) = result {
        eprintln!("archive worker: {error}");
        std::process::exit(1);
    }
}
