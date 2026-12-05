use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

const HELLO: [(&str, &[u8]); 2] = [
    (
        "mod.json",
        include_bytes!("../../tools/victory-mods-lua/sdk/examples/lua/hello/mod.json"),
    ),
    (
        "mod.lua",
        include_bytes!("../../tools/victory-mods-lua/sdk/examples/lua/hello/mod.lua"),
    ),
];

fn install_hello(lua: &Path) -> Result<()> {
    fs::create_dir_all(lua)?;
    let dest = lua.join("hello");
    if !dest.exists() {
        let staged = tempfile::tempdir_in(lua)?;
        for (name, bytes) in HELLO {
            fs::write(staged.path().join(name), bytes)?;
        }
        if let Err(error) = fs::rename(staged.path(), &dest)
            && !dest.exists()
        {
            return Err(error.into());
        }
    }
    for (name, bytes) in HELLO {
        ensure!(
            fs::read(dest.join(name)).ok().as_deref() == Some(bytes),
            "existing hello in {} differs from the original; local files were preserved",
            dest.display()
        );
    }
    println!("Palmhook hello: {}", dest.display());
    Ok(())
}

fn replace_dll(from: &Path, to: &Path) -> Result<()> {
    let mut source = fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut temp =
        tempfile::NamedTempFile::new_in(to.parent().context("missing target directory")?)?;
    std::io::copy(&mut source, &mut temp)?;
    temp.flush()?;
    temp.persist(to).with_context(|| {
        format!(
            "installing {} (close VIctory before rebuilding)",
            to.display()
        )
    })?;
    Ok(())
}

pub fn build(root: &Path, hello: bool) -> Result<()> {
    ensure!(
        cfg!(windows),
        "the Play-Optimized Lua companion requires Windows"
    );
    let target = root.join("target");
    let companion = target.join("mods-companion");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(&cargo)
        .current_dir(root)
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "victory",
            "--target-dir",
        ])
        .arg(&target)
        .status()
        .context("building VIctory")?;
    ensure!(status.success(), "VIctory build failed");
    // The DLL owns its Lua VMs and unwinds inside its ABI. The game keeps its
    // normal panic=abort/LTO release profile; each workspace has its own lock.
    let status = Command::new(cargo)
        .current_dir(root.join("tools/victory-mods-lua"))
        .args(["build", "--release", "--locked", "--target-dir"])
        .arg(&companion)
        .status()
        .context("building the Lua companion")?;
    ensure!(status.success(), "Lua companion build failed");
    let dll = "victory_mods_lua.dll";
    let dest = target.join("release").join(dll);
    replace_dll(&companion.join("release").join(dll), &dest)?;
    println!("Palmhook Lua companion: {}", dest.display());
    if hello {
        let layout = victory_mods::Layout::current()?;
        fs::create_dir_all(layout.root.join("companions"))?;
        install_hello(&layout.lua)?;
        let catalog = victory_mods::Catalog::discover(layout)?;
        if !catalog
            .packages
            .iter()
            .any(|p| p.kind == victory_mods::Kind::Lua && p.name == "hello" && p.enabled)
        {
            println!("The saved profile disables hello. Enable it from F1 for the next start.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_install_is_repeatable_and_preserves_user_edits() {
        let temp = tempfile::tempdir().unwrap();
        install_hello(temp.path()).unwrap();
        install_hello(temp.path()).unwrap();
        let entry = temp.path().join("hello/mod.lua");
        fs::write(&entry, b"-- player edit").unwrap();
        assert!(install_hello(temp.path()).is_err());
        assert_eq!(fs::read(entry).unwrap(), b"-- player edit");
    }
}
