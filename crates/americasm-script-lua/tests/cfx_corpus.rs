//! Every `.lua` file of a folder of FiveM resources must compile after the CfxLua rewrite.
//! Run with `CFX_CORPUS_DIR=<folder> cargo test -p americasm-script-lua --test cfx_corpus -- --ignored`.

use americasm_script_lua::{
    cfx_syntax::rewrite_cfx_syntax, hash_literals::rewrite_backtick_hashes,
};

fn lua_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name()
                .is_some_and(|n| n == ".git" || n == "node_modules")
            {
                continue;
            }
            lua_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "lua") {
            out.push(p);
        }
    }
}

#[test]
#[ignore = "needs CFX_CORPUS_DIR"]
fn every_corpus_lua_file_compiles() {
    let dir = std::env::var("CFX_CORPUS_DIR").expect("CFX_CORPUS_DIR");
    let mut files = Vec::new();
    lua_files(std::path::Path::new(&dir), &mut files);
    files.sort();
    let lua = mlua::Lua::new();
    let (mut ok, mut plain_ok, mut failed) = (0, 0, Vec::new());
    for f in &files {
        let Ok(src) = std::fs::read_to_string(f) else {
            continue;
        };
        let src = src.strip_prefix('\u{feff}').unwrap_or(&src);
        if lua.load(src).into_function().is_ok() {
            plain_ok += 1;
        }
        let a = rewrite_backtick_hashes(src);
        let b = rewrite_cfx_syntax(&a);
        assert_eq!(src.lines().count(), b.lines().count(), "{}", f.display());
        match lua
            .load(&*b)
            .set_name(f.display().to_string())
            .into_function()
        {
            Ok(_) => ok += 1,
            Err(e) => failed.push(format!("{}: {e}", f.display())),
        }
    }
    eprintln!(
        "{} files, {plain_ok} compile as plain Lua, {ok} after the rewrite",
        files.len()
    );
    for f in &failed {
        eprintln!("FAIL {f}");
    }
    assert!(failed.is_empty(), "{} files do not compile", failed.len());
}
