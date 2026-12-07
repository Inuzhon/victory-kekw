    use super::*;
    use std::{io::Write, sync::Arc};
    #[test]
    #[ignore = "requires the experimental bridge and Microsoft runtime DLLs beside the test executable"]
    fn native_byte_parity_and_eof() {
        let path=std::env::temp_dir().join(format!("victory-ds-test-{}", std::process::id()));
        let src: Vec<u8>=(0..1_000_000u32).map(|x| ((x*17+(x>>9))&255) as u8).collect();
        let mut f=File::create(&path).unwrap(); f.write_all(&src).unwrap(); drop(f);
        let f=File::open(&path).unwrap(); eprintln!("opening native"); let native=Arc::new(NativeFile::open(&f).expect("bridge and runtime available")); eprintln!("opened native");
        let mut threads=vec![];
        for n in 0..4 { let native=native.clone(); let src=src.clone(); threads.push(std::thread::spawn(move || {
            for i in 0..50 { if i == 0 {eprintln!("worker {n} start");} let offset=n*50000+i*239; let mut b=vec![0;8193]; native.read(&mut b,offset as u64).unwrap(); assert_eq!(b,&src[offset..offset+b.len()]); }
        })); }
        eprintln!("joining"); for t in threads {t.join().unwrap()}; eprintln!("joined");
        assert!(native.read(&mut [0;16],1_000_001).is_err());
        drop(native); drop(f); std::fs::remove_file(path).unwrap();
    }
