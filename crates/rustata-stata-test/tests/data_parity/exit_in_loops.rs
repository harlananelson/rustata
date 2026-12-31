//! `exit` in a `foreach` or `forvalues`: below version 17 it goes on with the next pass, like
//! `continue`, and leaves only from the last one. From version 17 on it always leaves.

use rustata_stata_test::{DiffCase, GoldenStore, run_case_from_env};

fn check(id: &str, script: &str) {
    // The loop behind `do exits.do`.
    let file = "forvalues i = 1/3 {
quietly replace passes = passes + 1 in $row
if 1 exit
quietly replace passes = 100 in $row
}
quietly replace behind = 1 in $row
";
    let case = DiffCase::new(id, script)
        .with_input_file("exits.do", file.into())
        .compare_dataset(true);
    run_case_from_env(&case, &GoldenStore::workspace_default())
        .unwrap_or_else(|e| panic!("parity failed: {e:?}"));
}

/// Loops, where `mk text` notes that it ran. The lines `mk after` behind each show whether the loop
/// left its program.
const LOOPS: &[(&str, &str)] = &[
    (
        "every pass",
        "forvalues i = 1/3 {\nmk `i'\nexit\nmk never\n}",
    ),
    ("down", "forvalues i = 5(-2)0 {\nmk `i'\nexit 0\n}"),
    ("one pass", "forvalues i = 4/4 {\nmk `i'\nexit\n}"),
    ("no pass", "forvalues i = 1/0 {\nexit\n}"),
    ("in", "foreach i in a \"b c\" d {\nmk `i'\nexit, clear\n}"),
    ("varlist", "foreach i of varlist a1-a3 {\nmk `i'\nexit\n}"),
    ("newlist", "foreach i of newlist n1-n3 {\nmk `i'\nexit\n}"),
    ("numlist", "foreach i of numlist 1/2 7 {\nmk `i'\nexit\n}"),
    (
        "global",
        "global list \"a b\"\nforeach i of global list {\nmk `i'\nexit\n}",
    ),
    (
        "list that grows in its last pass",
        "local list \"a b\"\nforeach i of local list {\nmk `i'\nif \"`i'\" == \"b\" {\nlocal list \"a b c\"\nexit\n}\n}",
    ),
    (
        "second pass",
        "forvalues i = 1/3 {\nmk `i'\nif `i' == 2 exit\nmk rest\n}",
    ),
    (
        "last pass",
        "forvalues i = 1/3 {\nmk `i'\nif `i' == 3 exit\nmk rest\n}",
    ),
    (
        "else",
        "forvalues i = 1/3 {\nif `i' == 2 {\nmk two\n}\nelse {\nexit\n}\nmk rest\n}",
    ),
    (
        "capture",
        "forvalues i = 1/3 {\nmk `i'\ncapture exit\nmk rest\n}",
    ),
    (
        "blocks",
        "forvalues i = 1/3 {\ncapture {\nquietly {\nmk `i'\nexit\n}\n}\nmk rest\n}",
    ),
    (
        "text behind a brace",
        "forvalues i = 1/3 {\nif 1 {\nmk `i'\nexit\n} text\nmk rest\n}",
    ),
    (
        "error",
        "capture forvalues i = 1/3 {\nmk `i'\nexit 5\n}\nmk rc`=_rc'",
    ),
    (
        "captured loop",
        "capture {\nforvalues i = 1/2 {\nmk `i'\nexit\n}\nmk inside\n}",
    ),
    (
        "loop in if",
        "if 1 {\nforvalues i = 1/2 {\nmk `i'\nexit\n}\nmk inside\n}",
    ),
    (
        "break",
        "forvalues i = 1/4 {\nmk `i'\nif `i' == 3 continue, break\nexit\n}",
    ),
    (
        "continue at last",
        "forvalues i = 1/3 {\nmk `i'\nif `i' == 3 continue\nexit\n}",
    ),
    (
        "while",
        "local k 0\nwhile `k' < 3 {\nlocal ++k\nmk `k'\nexit\n}",
    ),
    (
        "while inside",
        "forvalues i = 1/3 {\nlocal k 0\nwhile `k' < 3 {\nlocal ++k\nmk `i'`k'\nif `k' == 2 exit\n}\nmk inside\n}",
    ),
    (
        "inside while",
        "local k 0\nwhile `k' < 3 {\nlocal ++k\nforvalues i = 1/2 {\nmk `k'`i'\nexit\n}\nmk inside\n}",
    ),
    (
        "nested, first pass",
        "forvalues i = 1/2 {\nforeach j in a b {\nmk `i'`j'\nif \"`j'\" == \"a\" exit\n}\nmk inside\n}",
    ),
    (
        "nested, last pass",
        "forvalues i = 1/2 {\nforeach j in a b {\nmk `i'`j'\nif \"`j'\" == \"b\" exit\n}\nmk inside\n}",
    ),
    (
        "newer version inside",
        "forvalues i = 1/3 {\nmk `i'\nversion 19\nexit\n}",
    ),
    (
        "older version inside",
        "forvalues i = 1/3 {\nmk `i'\nversion 12\nexit\n}",
    ),
    (
        "program that exits",
        "forvalues i = 1/2 {\nleaves\nmk `i'\n}",
    ),
    // Enough passes for whatever is kept of lines that ran before.
    (
        "many passes, exits late",
        "local s 0\nforvalues i = 1/90 {\nlocal s = `s' + `i'\nquietly replace a1 = a1 + `i' in 2\nif `i' == 60 | `i' > 80 exit\nlocal s = `s' + 1000\nquietly replace a2 = a2 + a1 in 2\nglobal sums \"`s' `=a1[2]' `=a2[2]'\"\n}",
    ),
    (
        "many passes, exits often",
        "local s 0\nforeach i of numlist 1/90 {\nlocal s = `s' + `i'\nif mod(`i', 3) {\nif mod(`i', 2) exit\nlocal s = `s' + 1000\n}\nscalar total = `s'\nglobal sums \"`=total'\"\n}",
    ),
    (
        "many passes, nested",
        "local s 0\nforvalues i = 1/40 {\nforvalues j = 1/3 {\nlocal s = `s' + `j'\nglobal sums \"`s'\"\nif `j' == 2 + mod(`i', 2) exit\nlocal s = `s' + 100\n}\nlocal s = `s' + 10000\n}",
    ),
];

/// A row holds what each version makes of a loop, run by a program and straight from a do-file.
#[test]
fn exit_in_loops_follows_the_version() {
    let rows = LOOPS.len();
    let mut script = format!(
        "program define leaves\nexit\nend\nclear\nset obs {rows}\ngenerate str32 loop = \"\"\n\
         forvalues i = 1/3 {{\ngenerate double a`i' = `i'\n}}\n",
    );
    let versions = ["7", "9", "16.1", "17", "19"];
    script.push_str("generate str244 program = \"\"\ngenerate str244 dofile = \"\"\n");
    for (row, (name, text)) in LOOPS.iter().enumerate() {
        let row = row + 1;
        script.push_str(&format!("quietly replace loop = \"{name}\" in {row}\n"));
        let lines = format!("{text}\nmk after");
        let lines = lines.lines().map(|line| match line.strip_prefix("mk ") {
            Some(note) => format!("global trail \"$trail {note}\"\n"),
            None => format!("{line}\n"),
        });
        let lines = lines.collect::<String>();
        for (column, version) in versions.iter().enumerate() {
            // Below version 8 Stata wants braces behind `if`: r(100).
            let one_line = |line: &str| line.starts_with("if ") && !line.ends_with('{');
            if *version == "7" && text.lines().any(one_line) {
                continue;
            }
            let start =
                "global trail\nglobal sums\nquietly replace a1 = 1\nquietly replace a2 = 2\n";
            let store = |place: &str| {
                format!(
                    "version 19\nquietly replace {place} = {place} + \"{version}:$trail $sums, \" in {row}\n"
                )
            };
            script.push_str(&format!(
                "program define p{row}_{column}\nversion {version}\n{lines}end\n{start}p{row}_{column}\n{}\
                 {start}version {version}\n{lines}{}",
                store("program"),
                store("dofile"),
            ));
        }
    }
    script.push_str("drop a1 a2 a3\n* @OBSERVE\n");
    check("exit_in_loops_follows_the_version", &script);
}

/// The version of the caller counts for the prefix `version #:`, a program without a version of its
/// own, and a file.
#[test]
fn exit_in_loops_of_other_callers() {
    check(
        "exit_in_loops_of_other_callers",
        r#"
program define no_version
    forvalues i = 1/3 {
        quietly replace passes = passes + 1 in $row
        exit
    }
    quietly replace behind = 1 in $row
end
program define own_version
    version 17
    no_version
end
clear
set obs 10
generate str12 how = ""
generate passes = 0
generate behind = 0
global row 0
foreach v in 12 17 {
    foreach how in no_version own_version "do exits.do" "run exits.do" "include exits.do" {
        global row = $row + 1
        quietly replace how = "`how'" in $row
        version `v': `how'
    }
}
* @OBSERVE
"#,
    );
}
