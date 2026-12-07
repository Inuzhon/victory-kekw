use super::*;

#[test]
fn model_packages_check_the_build_and_resolve_members_inside_the_package() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("package");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("mesh.bin"), [1, 2, 3]).unwrap();
    std::fs::write(dir.path().join("outside.bin"), [4, 5, 6]).unwrap();
    let manifest = r#"{"version":1,"game_blake3":"target","archive":"pack/a.rpf","blocks":[
        {"offset":42,"source_bytes":3,"codec":"stored","original_blake3":"hash","file":"mesh.bin"}]}"#;
    std::fs::write(folder.join(MANIFEST), manifest).unwrap();
    let pack = ModelPack::load(&folder, "target").unwrap();
    assert_eq!(pack.archive, Path::new("pack/a.rpf"));
    let Replacement::Blocks(blocks) = pack.replacement else { panic!("expected a block package"); };
    assert_eq!(blocks[0].replacement, [1, 2, 3]);
    assert!(ModelPack::load(&folder, "another-build").is_err());
    std::fs::write(folder.join(MANIFEST), manifest.replace("mesh.bin", "../outside.bin")).unwrap();
    assert!(ModelPack::load(&folder, "target").is_err());
}

#[test]
fn archive_replacement_requires_a_local_copy_with_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("levels.rpf"), b"replacement").unwrap();
    let manifest = r#"{"version":2,"game_blake3":"target","archive":"pack/levels.rpf","patched_archive":"levels.rpf"}"#;
    let path = dir.path().join(MANIFEST);
    std::fs::write(&path, manifest).unwrap();
    let pack = ModelPack::load(dir.path(), "target").unwrap();
    let Replacement::Archive(archive) = pack.replacement else { panic!("expected an archive package"); };
    assert_eq!(archive, dir.path().join("levels.rpf").canonicalize().unwrap());
    std::fs::write(&path, manifest.replace("\"patched_archive\":\"levels.rpf\"", "\"patched_archive\":\"../levels.rpf\"")).unwrap();
    assert!(ModelPack::load(dir.path(), "target").is_err());
    std::fs::write(&path, manifest.replace("pack/levels.rpf", "pack/other.rpf")).unwrap();
    assert!(ModelPack::load(dir.path(), "target").is_err());
}
