//! Pure-Rust `estimates store` / `estimates restore` / `estimates replay` / `estimates drop` /
//! `estimates clear` / `estimates dir`.
//!
//! `estimates store <name>` snapshots the active `EstimationResult` and `e()` return store,
//! sets `e(_estimates_name) = <name>`, materializes the Stata `byte` variable `_est_<name>`
//! (`%8.0g`, label `"esample() from estimates store"`), and with `, nocopy` clears the active
//! estimation after storing.
//! `estimates restore <name>` restores `e(b)`, `e(V)`, `e()` scalars/macros/extra matrices,
//! `e(_estimates_name)`, fitted design (for `predict`), and derives `e(sample)` directly from
//! the live dataset column `_est_<name>` (or all-false if `_est_<name>` was dropped).
//!
//! `_est_<name>` is tri-state like Stata's physical `byte` variable: `1`, `0`, or missing for
//! observations added after `estimates store` (by `merge`, `append`, or `set obs`). A missing
//! cell (any of `.`, `.a`-`.z`) is outside the restored `e(sample)` and stays missing in the
//! re-materialized `_est_<name>`. Restoring the results that are already active
//! (`e(_estimates_name) == name`) is a no-op, so the variable keeps its position and contents.

use std::collections::{HashMap, HashSet};

use crate::commands::result_tables::information_criteria;
use crate::commands::{parse_options, split_options};
use crate::dataset::{ColumnData, PackedByte, PackedCol, StataNum, StataVariable};
use crate::estimation::EstimationResult;
use crate::estimation::result::{FactorNote, NameNotes};
use crate::runtime::ado_support::{fit_notes, settle_result_notes};
use crate::session::{
    DisplayedEtable, MatrixCell, SessionError, StataMissing, StataScalar, StataSession,
    StoredEstimateSlot,
};

const EST_SAMPLE_LABEL: &str = "esample() from estimates store";

/// Execute `estimates store|restore|drop|clear|dir ...`.
pub fn exec_estimates(session: &mut StataSession, rest: &str) -> Result<(), SessionError> {
    let (main_raw, opts_raw) = split_options(rest);
    let opts = parse_options(opts_raw)?;
    let trimmed = main_raw.trim();
    if trimmed.is_empty() {
        return Err(SessionError::syntax(
            "estimates requires a subcommand (store, restore, drop, clear, dir)",
        ));
    }

    let mut parts = trimmed.split_whitespace();
    let sub_raw = parts.next().expect("non-empty");
    let sub_lower = sub_raw.to_ascii_lowercase();
    let tail_tokens: Vec<&str> = parts.collect();

    // Before Stata 8 `estimates` was the command that is `_estimates` now.
    let is_held = "hold".starts_with(sub_raw) || "unhold".starts_with(sub_raw);
    if session.version_num() < 8.0 && (is_held || sub_raw == "drop") {
        crate::runtime::ado_spine::exec_estimates(session, rest.trim())
    } else if "store".starts_with(&sub_lower) && sub_lower.len() >= 3 {
        exec_estimates_store(session, &tail_tokens, &opts)
    } else if "restore".starts_with(&sub_lower) && sub_lower.len() >= 3 {
        if !opts.is_empty() {
            return Err(SessionError::syntax(format!(
                "option {} not allowed on estimates restore",
                opts[0].name
            )));
        }
        exec_estimates_restore(session, &tail_tokens)
    } else if sub_lower == "drop" {
        if !opts.is_empty() {
            return Err(SessionError::syntax(format!(
                "option {} not allowed on estimates drop",
                opts[0].name
            )));
        }
        exec_estimates_drop(session, &tail_tokens)
    } else if sub_lower == "clear" {
        if !opts.is_empty() || !tail_tokens.is_empty() {
            return Err(SessionError::syntax(
                "estimates clear takes no arguments or options",
            ));
        }
        exec_estimates_clear(session)
    } else if sub_lower == "save" || sub_lower == "use" {
        let tail_raw = trimmed[sub_raw.len()..].trim();
        let tokens = crate::commands::split_quoted_tokens(tail_raw)?;
        let args: Vec<&str> = tokens.iter().map(String::as_str).collect();
        if sub_lower == "save" {
            exec_estimates_save(session, &args, &opts)
        } else {
            exec_estimates_use(session, &args, &opts)
        }
    } else if sub_lower.len() >= 3 && "table".starts_with(&sub_lower) {
        exec_estimates_table(session, &tail_tokens, &opts)
    } else if sub_lower.len() >= 4 && "stats".starts_with(&sub_lower) {
        exec_estimates_stats(session, &tail_tokens, &opts)
    } else if matches!(
        sub_lower.as_str(),
        "post"
            | "repost"
            | "local"
            | "loca"
            | "loc"
            | "scalar"
            | "scala"
            | "scal"
            | "sca"
            | "matrix"
            | "matri"
            | "matr"
            | "mat"
            | "display"
            | "displa"
            | "displ"
            | "disp"
            | "dis"
            | "di"
    ) {
        if session.version_num() < 8.0 {
            crate::runtime::exec_ereturn_direct(session, rest.trim())
        } else {
            Err(SessionError::runtime(
                198,
                format!("the subcommand {sub_lower} has been moved from estimates to ereturn"),
            ))
        }
    } else if sub_lower == "dir" {
        for opt in &opts {
            let l = opt.name.to_ascii_lowercase();
            if (l == "estsystem" || l == "estimates") && opt.arg.is_none() {
                continue;
            }
            if !l.is_empty() && "width".starts_with(&l) && opt.arg.is_some() {
                let raw = opt.arg.as_deref().unwrap_or("").trim();
                raw.parse::<usize>()
                    .map_err(|_| SessionError::syntax(format!("invalid width({raw})")))?;
                continue;
            }
            return Err(SessionError::syntax(format!(
                "option {} not allowed on estimates dir",
                opt.name
            )));
        }
        exec_estimates_dir(session, &tail_tokens)
    } else if is_held {
        let text = format!("{sub_raw}: invalid subcommand");
        Err(SessionError::syntax(text))
    } else if !sub_lower.is_empty() && "replay".starts_with(&sub_lower) {
        exec_estimates_replay(session, &tail_tokens, opts_raw)
    } else {
        Err(SessionError::not_implemented(format!(
            "estimates {sub_lower} is not supported"
        )))
    }
}

fn exec_estimates_store(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let mut title_override: Option<String> = None;
    let mut nocopy = false;
    for opt in opts {
        let lower = opt.name.to_ascii_lowercase();
        if lower.len() >= 2 && "title".starts_with(&lower) {
            let arg = opt
                .arg
                .as_deref()
                .ok_or_else(|| SessionError::syntax("title() requires a string"))?;
            let raw = arg.trim();
            let stripped = raw
                .strip_prefix("`\"")
                .and_then(|s| s.strip_suffix("\"'"))
                .unwrap_or_else(|| raw.trim_matches('"'));
            title_override = Some(stripped.to_string());
        } else if lower == "nocopy" {
            opt.no_arg()?;
            nocopy = true;
        } else {
            return Err(SessionError::not_implemented(format!(
                "option {} on estimates store is not supported",
                opt.name
            )));
        }
    }

    if args.len() != 1 {
        return Err(SessionError::syntax("estimates store requires one name"));
    }
    let name = args[0];
    if !crate::commands::is_valid_stata_name_syntax(name) || name.len() + 5 > 32 {
        return Err(SessionError::syntax(format!(
            "invalid estimation name `{name}`"
        )));
    }

    // Stata stores only results that carry `e(cmd)` (`ereturn post b` alone is not enough).
    let has_active = session
        .e_returns()
        .macros
        .get("cmd")
        .is_some_and(|c| !c.is_empty())
        || session
            .active_estimation()
            .is_some_and(|est| !est.cmd.is_empty());
    if !has_active {
        return Err(SessionError::runtime(301, "last estimates not found"));
    }

    // The copy carries the notes of its names, since the data may change.
    fit_notes(session, &[]);
    let mut e_returns = session.e_returns().clone();
    let mut estimation = session.active_estimation().cloned();
    e_returns.set_macro("_estimates_name", name.to_string());
    if let Some(est) = estimation.as_mut() {
        est.macros
            .insert("_estimates_name".to_string(), name.to_string());
    }
    if let Some(title) = &title_override {
        e_returns.set_macro("_estimates_title", title.clone());
        if let Some(est) = estimation.as_mut() {
            est.macros
                .insert("_estimates_title".to_string(), title.clone());
        }
    }

    let n_obs = session.dataset().n_obs();
    let has_esample = session
        .e_sample()
        .is_some_and(|m| m.len() == n_obs && m.iter().any(|&b| b));
    let mask = match session.e_sample() {
        Some(m) if m.len() == n_obs => m.to_vec(),
        _ => vec![false; n_obs],
    };

    // If overwriting an existing slot that held a custom physical sample variable (e.g. from
    // `_estimates hold m, estimates varname(custom_v)`), drop that superseded variable so it is
    // not orphaned (matching black-box Stata 19.5).
    // Black-box Stata 19.5: `estimates store` never marks the dataset as changed (`c(changed)`
    // stays 0 even when `_est_<name>` is added or replaced, including on an empty dataset), and
    // omits creating `_est_<name>` when the active estimation has no `e(sample)` (e.g. `estpost`).
    let was_dirty = session.dataset().is_dirty();
    if let Some(old_var) = session
        .stored_estimates()
        .get(name)
        .map(StoredEstimateSlot::effective_sample_var)
        && (old_var != format!("_est_{name}") || !has_esample)
    {
        let _ = session.dataset_mut().remove_variable(&old_var);
    }
    session.set_stored_estimate_sample(name, mask.clone())?;
    if has_esample {
        sync_est_sample_var(session, name, &mask)?;
    }
    if !was_dirty {
        session.dataset_mut().mark_clean();
    }

    if nocopy {
        // Black-box: moving the results reverses their `e()` scalar list, as restoring them does.
        crate::estimation::outreg::reverse_e_scalar_list(&mut e_returns);
        settle_result_notes(session);
    }
    // Black-box Stata 19.5: only the results themselves stay those of a file, not a copy.
    e_returns.is_from_file &= nocopy;
    let slot = StoredEstimateSlot {
        name: name.to_string(),
        e_returns,
        estimation,
        sample_var: None,
    };
    session.store_estimate_slot(slot);

    if nocopy {
        // Stata `estimates store m, nocopy` moves the active estimation into storage and
        // clears the active `e()` store (`predict` afterwards returns `_rc = 301`).
        session.clear_estimation();
    } else {
        // Black-box Stata 19.5: `estimates store` tags active results with `_estimates_name`
        // and preserves `title()` on active results so `esttab .` and subsequent `eststo m2`
        // inherit the stored title.
        session
            .e_returns_mut()
            .set_macro("_estimates_name", name.to_string());
        if let Some(title) = &title_override {
            session
                .e_returns_mut()
                .set_macro("_estimates_title", title.clone());
        }
        if let Some(est) = session.active_estimation().cloned() {
            let mut updated = est;
            updated
                .macros
                .insert("_estimates_name".to_string(), name.to_string());
            if let Some(title) = title_override {
                updated.macros.insert("_estimates_title".to_string(), title);
            }
            // Naming the active results is not a new estimation: Stata keeps the constraints
            // of the last `test` available to `test ..., accumulate`.
            let generation = session.estimation_generation();
            let preserved = session
                .test_constraints()
                .filter(|tc| tc.generation == generation)
                .cloned();
            session.set_active_estimation(Some(updated));
            if let Some(mut tc) = preserved {
                tc.generation = session.estimation_generation();
                session.set_test_constraints(Some(tc));
            }
        }
    }
    Ok(())
}

fn exec_estimates_restore(session: &mut StataSession, args: &[&str]) -> Result<(), SessionError> {
    // Black-box Stata 19.5: `estimates restore` replaces every earlier `r()` result (so the
    // `r(table)` / `r(level)` of an intervening fit never survive): a successful restore leaves
    // only `r(names)`, the restored name; a failed one (unknown or missing name, `r(111)`)
    // leaves `r()` empty.
    session.r_returns_mut().clear();
    if args.len() > 1 {
        return Err(SessionError::syntax("estimates restore requires one name"));
    }
    let Some(&name) = args.first() else {
        return Err(SessionError::runtime(111, "estimation result not found"));
    };
    let mut slot = session
        .stored_estimates()
        .get(name)
        .cloned()
        .ok_or_else(|| SessionError::runtime(111, format!("estimation result {name} not found")))?;
    session.r_returns_mut().set_macro("names", name.to_string());

    // Stata leaves already-active results untouched: `e(sample)` is not re-derived and
    // `_est_<name>` neither moves nor is rebuilt.
    if crate::estimation::outreg::active_is_stored(session, name) {
        session.set_last_rc(0);
        session.write_output_line(&format!("(results {name} are active now)"));
        return Ok(());
    }

    // Derive `e(sample)` directly from the slot's physical dataset column (`_est_<name>` for
    // `estimates store`, or custom/bare sample var for `_estimates hold ..., estimates`).
    let n_obs = session.dataset().n_obs();
    let var_name = slot.effective_sample_var();
    // Physical cells: `1`/`0`, or a missing tag for rows added after `estimates store`.
    let physical = if let Some(var) = session.dataset().variable(&var_name) {
        if !var.storage_type().is_numeric() {
            return Err(SessionError::runtime(
                109,
                format!("variable {var_name} is not numeric"),
            ));
        }
        let Some(cells) = sample_cells(var.data()) else {
            return Err(SessionError::runtime(
                6,
                format!("variable {var_name} contains values other than 0 and 1"),
            ));
        };
        Some(cells)
    } else {
        None
    };
    let restored_mask: Vec<bool> = match &physical {
        Some(cells) => cells.iter().map(|cell| *cell == IN_SAMPLE).collect(),
        None => vec![false; n_obs],
    };

    // Black-box Stata 19.5: the swap reverses the `e()` scalar list on both sides (the order
    // `outreg2, e(all)` prints).
    if let Some(stored) = session.stored_estimates_mut().get_mut(name) {
        crate::estimation::outreg::reverse_e_scalar_list(&mut stored.e_returns);
        // Moved results stay those of a file only the first time they come back.
        stored.e_returns.is_from_file = false;
    }
    crate::estimation::outreg::reverse_e_scalar_list(&mut slot.e_returns);
    slot.e_returns
        .set_macro("_estimates_name", name.to_string());
    *session.e_returns_mut() = slot.e_returns;
    let mut active_est = slot.estimation;
    if let Some(est) = active_est.as_mut() {
        est.macros
            .insert("_estimates_name".to_string(), name.to_string());
        est.esample = restored_mask.clone();
    }
    session.set_active_estimation(active_est);
    session.set_e_sample(Some(restored_mask.clone()))?;
    // Match Stata `estimates restore`: if `_est_<name>` exists, move it to the end of the
    // variable list; if it was dropped, leave it absent.
    if let Some(cells) = physical {
        let _ = session.dataset_mut().remove_variable(&var_name);
        if cells.iter().any(|cell| cell.is_missing()) {
            let tri: Vec<Option<bool>> = cells
                .iter()
                .map(|cell| (!cell.is_missing()).then_some(*cell == IN_SAMPLE))
                .collect();
            sync_est_sample_cells_var(session, &var_name, cells)?;
            let _ = session.set_stored_estimate_sample_tristate(name, &tri);
        } else {
            sync_est_sample_cells_var(session, &var_name, cells)?;
            let _ = session.set_stored_estimate_sample(name, restored_mask);
        }
    } else {
        session.dataset_mut().remove_stored_sample(name);
    }
    session.set_last_rc(0);
    session.write_output_line(&format!("(results {name} are active now)"));
    Ok(())
}

#[derive(Debug, Clone)]
enum ReplayTarget {
    Active,
    Stored(String),
}

fn has_active_estimation_cmd(session: &StataSession) -> bool {
    session
        .e_returns()
        .macros
        .get("cmd")
        .is_some_and(|c| !c.trim().is_empty())
        || session
            .active_estimation()
            .is_some_and(|est| !est.cmd.trim().is_empty())
}

/// Derive a read-only `e(sample)` mask for a stored slot without touching any dataset column or
/// dirty flag (tolerating dropped `_est_<name>` columns, matching Stata 19.5 `estimates replay`).
fn derive_replay_sample_mask(session: &StataSession, slot: &StoredEstimateSlot) -> Vec<bool> {
    let n_obs = session.dataset().n_obs();
    let var_name = slot.effective_sample_var();
    if let Some(var) = session.dataset().variable(&var_name)
        && var.storage_type().is_numeric()
    {
        let mut mask = Vec::with_capacity(n_obs);
        for row in 0..n_obs {
            mask.push(matches!(
                var.data().get_num(row),
                Some(StataNum::Finite(1.0))
            ));
        }
        return mask;
    }
    slot.estimation
        .as_ref()
        .filter(|est| est.esample.len() == n_obs)
        .map(|est| est.esample.clone())
        .unwrap_or_else(|| vec![false; n_obs])
}

/// Execute `estimates replay [namelist | . | _all] [, noheader <replay_options>]`.
///
/// Black-box StataNow/SE 19.5 parity:
/// - Clears `r()` on entry; empty `_all` succeeds with `rc = 0` and empty `r()`.
/// - Empty namelist or `.` replays the active estimation (`r(301)` if none); wildcards (`*`, `?`)
///   and explicit names validate atomically (`r(111)` if any pattern matches nothing).
/// - `noheader` (`noh`+) is consumed by `estimates replay` to suppress the `Model <name>` banner
///   (so it succeeds even for commands like `anova` whose own replay rejects `noheader`); all other
///   options are forwarded verbatim to each replayed model's command.
/// - Replaying stored models preserves the caller's active `e()`, `e(sample)`, `test, accumulate`
///   constraints, `_est_*` dataset columns, and `c(changed)` (even on error), while syncing any
///   replay-time `e()` additions (e.g. `sureg, corr`) back onto the replayed stored slot.
fn exec_estimates_replay(
    session: &mut StataSession,
    args: &[&str],
    opts_raw: &str,
) -> Result<(), SessionError> {
    use crate::runtime::ado_loader::{OptionToken, split_option_tokens};

    session.r_returns_mut().clear();

    let mut suppress_banner = false;
    let mut forwarded_tokens: Vec<String> = Vec::new();
    for OptionToken { name, arg, raw } in split_option_tokens(opts_raw) {
        let lower = name.to_ascii_lowercase();
        if lower.len() >= 3 && "noheader".starts_with(&lower) {
            if arg.is_some() {
                return Err(SessionError::runtime(
                    198,
                    format!("option {name}() not allowed"),
                ));
            }
            suppress_banner = true;
        } else {
            forwarded_tokens.push(raw);
        }
    }
    let forwarded_opts = forwarded_tokens.join(" ");

    let has_active = has_active_estimation_cmd(session);
    let existing = session.stored_estimate_names().to_vec();
    let mut targets: Vec<ReplayTarget> = Vec::new();
    if args.is_empty() {
        if !has_active {
            return Err(SessionError::runtime(301, "last estimates not found"));
        }
        targets.push(ReplayTarget::Active);
    } else {
        for &raw_pat in args {
            let pat = crate::runtime::macros::unquote_stata_literal(raw_pat);
            if pat == "." {
                if !has_active {
                    return Err(SessionError::runtime(301, "last estimates not found"));
                }
                targets.push(ReplayTarget::Active);
            } else if pat == "_all" {
                for name in &existing {
                    targets.push(ReplayTarget::Stored(name.clone()));
                }
            } else {
                let mut matched = false;
                for name in &existing {
                    if crate::commands::wildcard_match(pat, name) {
                        matched = true;
                        targets.push(ReplayTarget::Stored(name.clone()));
                    }
                }
                if !matched {
                    return Err(SessionError::runtime(
                        111,
                        format!("estimation result {pat} not found"),
                    ));
                }
            }
        }
    }

    if targets.is_empty() {
        return Ok(());
    }

    let has_stored = targets.iter().any(|t| matches!(t, ReplayTarget::Stored(_)));
    if !has_stored {
        if let Err(err) = (|| -> Result<(), SessionError> {
            for target in &targets {
                if matches!(target, ReplayTarget::Active) {
                    if !suppress_banner && targets.len() > 1 && session.output_enabled() {
                        emit_replay_banner(session, None);
                    }
                    replay_current_estimation(session, &forwarded_opts)?;
                }
            }
            Ok(())
        })() {
            session.r_returns_mut().clear();
            return Err(err);
        }
        return Ok(());
    }

    let mut saved_e_returns = session.e_returns().clone();
    let mut saved_active_est = session.active_estimation().cloned();
    let mut saved_e_sample = session.e_sample().map(<[bool]>::to_vec);
    let saved_gen = session.estimation_generation();
    let saved_test_constraints = session
        .test_constraints()
        .filter(|tc| tc.generation == saved_gen)
        .cloned();
    let was_dirty = session.dataset().is_dirty();

    let mut last_replayed_stored_est: Option<EstimationResult> = None;
    let run_res: Result<(), SessionError> = (|| {
        for target in &targets {
            match target {
                ReplayTarget::Stored(name) => {
                    let slot = session
                        .stored_estimates()
                        .get(name)
                        .cloned()
                        .ok_or_else(|| {
                            SessionError::runtime(
                                111,
                                format!("estimation result {name} not found"),
                            )
                        })?;
                    let restored_mask = derive_replay_sample_mask(session, &slot);
                    let mut load_e = slot.e_returns.clone();
                    load_e.set_macro("_estimates_name", name.clone());
                    let mut load_est = slot.estimation.clone();
                    if let Some(est) = load_est.as_mut() {
                        est.macros
                            .insert("_estimates_name".to_string(), name.clone());
                        est.esample = restored_mask.clone();
                    }
                    *session.e_returns_mut() = load_e;
                    session.set_active_estimation(load_est);
                    let _ = session.set_e_sample(Some(restored_mask));

                    if !suppress_banner && session.output_enabled() {
                        emit_replay_banner(session, Some(name));
                    }
                    replay_current_estimation(session, &forwarded_opts)?;

                    // Persist any replay-time additions (e.g. `sureg, corr`) back onto the
                    // stored slot while preserving its name and sample-variable binding.
                    let mut updated_e = session.e_returns().clone();
                    updated_e.set_macro("_estimates_name", name.clone());
                    let mut updated_est = session.active_estimation().cloned();
                    if let Some(est) = updated_est.as_mut() {
                        est.macros
                            .insert("_estimates_name".to_string(), name.clone());
                    }
                    last_replayed_stored_est = updated_est.clone();
                    session.store_estimate_slot(StoredEstimateSlot {
                        name: name.clone(),
                        e_returns: updated_e,
                        estimation: updated_est,
                        sample_var: slot.sample_var,
                    });
                }
                ReplayTarget::Active => {
                    *session.e_returns_mut() = saved_e_returns.clone();
                    session.set_active_estimation(saved_active_est.clone());
                    let _ = session.set_e_sample(saved_e_sample.clone());

                    if !suppress_banner && session.output_enabled() {
                        emit_replay_banner(session, None);
                    }
                    replay_current_estimation(session, &forwarded_opts)?;

                    last_replayed_stored_est = None;
                    saved_e_returns = session.e_returns().clone();
                    saved_active_est = session.active_estimation().cloned();
                    saved_e_sample = session.e_sample().map(<[bool]>::to_vec);
                }
            }
        }
        Ok(())
    })();

    // Unconditionally restore the caller's active estimation, `e(sample)`, `test, accumulate`
    // state, and dataset dirty flag (even when replay errored partway through).
    *session.e_returns_mut() = saved_e_returns;
    session.set_active_estimation(saved_active_est);
    let _ = session.set_e_sample(saved_e_sample);
    if let Some(mut tc) = saved_test_constraints {
        tc.generation = session.estimation_generation();
        session.set_test_constraints(Some(tc));
    }
    if !was_dirty {
        session.dataset_mut().mark_clean();
    }

    if run_res.is_err() {
        session.r_returns_mut().clear();
    }
    run_res?;
    if let Some(DisplayedEtable::Estimation {
        replayed_est: Some(shown),
        ..
    }) = session.displayed_etable()
        && let Some(citype) = shown.macros.get("citype")
    {
        let (citype, shown) = (citype.clone(), shown.clone());
        let est = last_replayed_stored_est.get_or_insert(*shown);
        est.macros.insert("citype".to_string(), citype);
    }
    session.set_displayed_etable_replayed_est(last_replayed_stored_est);
    Ok(())
}

fn emit_replay_banner(session: &mut StataSession, stored_name: Option<&str>) {
    let label = stored_name
        .map(str::to_string)
        .or_else(|| {
            session
                .e_returns()
                .get_macro("_estimates_name")
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "active".to_string());
    let title = session
        .e_returns()
        .get_macro("_estimates_title")
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    session.write_output_line("");
    session.write_output_line(&"-".repeat(79));
    match title {
        Some(t) => session.write_output_line(&format!("Model {label} ({t})")),
        None => session.write_output_line(&format!("Model {label}")),
    }
    session.write_output_line(&"-".repeat(79));
}

fn is_native_bare_replay_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "regress"
            | "anova"
            | "margins"
            | "pwcompare"
            | "contrast"
            | "sureg"
            | "reg3"
            | "heckman"
            | "heckprobit"
            | "etregress"
            | "biprobit"
            | "mprobit"
            | "clogit"
            | "mixed"
            | "xtmixed"
            | "meglm"
            | "melogit"
            | "meprobit"
            | "mepoisson"
            | "menbreg"
            | "meologit"
            | "meoprobit"
            | "metobit"
            | "xtmelogit"
            | "ologit"
            | "oprobit"
            | "tobit"
            | "truncreg"
            | "intreg"
            | "xtreg"
            | "xtgls"
            | "xtpcse"
            | "xtgee"
            | "xtlogit"
            | "xtprobit"
            | "xtpoisson"
            | "xtnbreg"
            | "xtabond"
            | "xtregar"
            | "xtivreg"
            | "fracreg"
            | "ivprobit"
            | "meta"
            | "meta regress"
    )
}

fn is_native_fallback_replay_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "ivregress"
            | "ivreg"
            | "ivreg2"
            | "ivreghdfe"
            | "xtivreg2"
            | "reghdfe"
            | "areg"
            | "logit"
            | "logistic"
            | "probit"
            | "mlogit"
            | "poisson"
            | "nbreg"
            | "glm"
            | "ppmlhdfe"
            | "qreg"
            | "sqreg"
            | "bsqreg"
            | "iqreg"
            | "newey"
            | "rreg"
            | "suest"
            | "mean"
            | "proportion"
            | "ratio"
            | "total"
            | "rdrobust"
            | "gmm"
            | "nl"
            | "arima"
            | "arch"
            | "var"
            | "vec"
            | "prais"
            | "ml"
            | "stcox"
            | "meta summarize"
    )
}

fn has_regress_extended_diopt(opts_raw: &str) -> bool {
    use crate::runtime::ado_loader::{OptionToken, split_option_tokens};
    split_option_tokens(opts_raw)
        .into_iter()
        .any(|OptionToken { name, .. }| {
            let l = name.to_ascii_lowercase();
            (l.len() >= 5 && "coeflegend".starts_with(&l))
                || matches!(
                    l.as_str(),
                    "cformat"
                        | "pformat"
                        | "sformat"
                        | "baselevels"
                        | "nobaselevels"
                        | "allbaselevels"
                        | "omitted"
                        | "noomitted"
                        | "noemptycells"
                        | "emptycells"
                        | "noci"
                        | "nopvalues"
                        | "nolstretch"
                        | "fvwrap"
                        | "fvwrapon"
                        | "beta"
                )
        })
}

fn replay_current_estimation(
    session: &mut StataSession,
    forwarded_opts: &str,
) -> Result<(), SessionError> {
    let prefix = session
        .e_returns()
        .get_macro("prefix")
        .unwrap_or("")
        .trim()
        .to_string();
    let cmd2 = session
        .e_returns()
        .get_macro("cmd2")
        .unwrap_or("")
        .trim()
        .to_string();
    let cmd = session
        .e_returns()
        .get_macro("cmd")
        .unwrap_or("")
        .trim()
        .to_string();
    let replay_cmd = if !cmd2.is_empty() {
        cmd2.as_str()
    } else if !cmd.is_empty() {
        cmd.as_str()
    } else {
        return Err(SessionError::runtime(301, "last estimates not found"));
    };

    let run_stmt = |session: &mut StataSession, head: &str| -> Result<(), SessionError> {
        let stmt = if forwarded_opts.trim().is_empty() {
            head.to_string()
        } else {
            format!("{head}, {forwarded_opts}")
        };
        let ctx = crate::runtime::ExecCtx {
            source_name: "<estimates replay>",
            depth: 1,
            loop_depth: 0,
        };
        crate::runtime::execute_expanded(session, ctx, 0, &stmt)?;
        Ok(())
    };

    // Prefix commands (`svy:`, `bootstrap:`, `jackknife:`)
    if prefix == "svy" {
        if matches!(cmd.as_str(), "ologit" | "oprobit") && session.active_estimation().is_some() {
            return run_stmt(session, &format!("svy: {cmd}"));
        }
        return replay_fallback_display(session, replay_cmd, &prefix, forwarded_opts);
    }
    if matches!(prefix.as_str(), "bootstrap" | "jackknife") {
        return replay_fallback_display(session, replay_cmd, &prefix, forwarded_opts);
    }

    // If results came from an ado/user `eclass` program (no Rust `active_estimation`), prefer
    // invoking that program directly when defined or autoloadable (e.g. `ivreg2.ado`).
    let has_prog_or_ado = session.program(replay_cmd).is_some()
        || crate::runtime::ado_loader::find_ado_file(session, replay_cmd).is_some();
    if session.active_estimation().is_none() && has_prog_or_ado {
        return run_stmt(session, replay_cmd);
    }

    // `pca` and `factor` do not post coefficient tables; validate allowed replay options directly.
    if replay_cmd == "pca" {
        use crate::estimation::result::{is_level_option, parse_level_option};
        use crate::runtime::ado_loader::{OptionToken, split_option_tokens};
        for OptionToken { name, arg, .. } in split_option_tokens(forwarded_opts) {
            let lower = name.to_ascii_lowercase();
            if is_level_option(&lower) {
                let _ = parse_level_option(arg.as_deref())?;
            } else {
                return Err(SessionError::option_not_allowed(&name));
            }
        }
        session.r_returns_mut().clear();
        return Ok(());
    }
    if replay_cmd == "factor" {
        use crate::runtime::ado_loader::{OptionToken, split_option_tokens};
        if let Some(OptionToken { name, .. }) =
            split_option_tokens(forwarded_opts).into_iter().next()
        {
            return Err(SessionError::option_not_allowed(&name));
        }
        session.r_returns_mut().clear();
        return Ok(());
    }

    if is_native_bare_replay_cmd(replay_cmd) {
        if replay_cmd == "regress" && has_regress_extended_diopt(forwarded_opts) {
            return replay_fallback_display(session, "regress", "", forwarded_opts);
        }
        if session.active_estimation().is_some()
            || matches!(replay_cmd, "margins" | "pwcompare" | "contrast")
        {
            run_stmt(session, replay_cmd)?;
            backfill_replay_r_table(session, replay_cmd, forwarded_opts)?;
            return Ok(());
        }
        return replay_fallback_display(session, replay_cmd, "", forwarded_opts);
    }

    if is_native_fallback_replay_cmd(replay_cmd) {
        return replay_fallback_display(session, replay_cmd, "", forwarded_opts);
    }

    if has_prog_or_ado {
        return run_stmt(session, replay_cmd);
    }

    Err(SessionError::not_implemented(format!(
        "command {replay_cmd} is unrecognized"
    )))
}

fn is_valid_stata_numfmt(fmt: &str) -> bool {
    let s = fmt.trim();
    let Some(rest) = s.strip_prefix('%') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let body = rest.strip_prefix('-').unwrap_or(rest);
    let body = body
        .strip_suffix("fc")
        .or_else(|| body.strip_suffix("gc"))
        .or_else(|| body.strip_suffix(['f', 'g', 'e']))
        .unwrap_or("");
    if body.is_empty() {
        return false;
    }
    let mut parts = body.split('.');
    let Some(w) = parts.next() else {
        return false;
    };
    if w.is_empty() || !w.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(d) => !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none(),
    }
}

fn replay_fallback_display(
    session: &mut StataSession,
    replay_cmd: &str,
    _prefix: &str,
    opts_raw: &str,
) -> Result<(), SessionError> {
    use crate::estimation::result::{
        DisplayOptions, abbreviated_display_option, is_level_option, parse_level_option,
    };
    use crate::runtime::ado_loader::{OptionToken, split_option_tokens};

    let mut level = crate::runtime::ado_spine::confidence_level(session);
    let mut saw_level = false;
    let mut display = DisplayOptions::default();
    let mut eform_title: Option<String> = None;
    let mut vsquish = false;
    if matches!(replay_cmd, "logistic" | "stcox") {
        display.eform = true;
    }
    let mut prop_citype = crate::estimation::mean::default_citype(session).to_string();
    let mut prop_percent = false;
    let mut saw_coeflegend = false;
    let mut saw_noci = false;
    let mut saw_nopvalues = false;
    let mut saw_baselevels = false;
    let mut saw_nobaselevels = false;
    let mut saw_omitted = false;
    let mut saw_noomitted = false;

    for OptionToken { name, arg, .. } in split_option_tokens(opts_raw) {
        let lower = name.to_ascii_lowercase();
        if is_level_option(&lower) {
            if saw_level {
                return Err(SessionError::runtime(
                    198,
                    "option level() specified more than once",
                ));
            }
            saw_level = true;
            level = parse_level_option(arg.as_deref())?;
        } else if let Some(dopt) = abbreviated_display_option(&lower)
            && arg.is_none()
        {
            if dopt == crate::estimation::result::DisplayOption::Vsquish {
                vsquish = true;
            }
            display.set(dopt);
        } else if replay_cmd == "proportion" && lower == "citype" {
            let raw = arg.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            if raw == "logit" || raw == "wald" {
                prop_citype = raw;
            } else {
                return Err(SessionError::not_implemented(format!(
                    "proportion replay: citype({raw})"
                )));
            }
        } else if replay_cmd == "proportion"
            && arg.is_none()
            && lower.len() >= 3
            && "percent".starts_with(&lower)
        {
            prop_percent = true;
        } else if arg.is_none()
            && ((lower == "or"
                && matches!(
                    replay_cmd,
                    "logit"
                        | "logistic"
                        | "ologit"
                        | "clogit"
                        | "melogit"
                        | "xtmelogit"
                        | "xtlogit"
                ))
                || (lower == "irr"
                    && matches!(
                        replay_cmd,
                        "poisson"
                            | "nbreg"
                            | "ppmlhdfe"
                            | "xtpoisson"
                            | "xtnbreg"
                            | "mepoisson"
                            | "menbreg"
                    ))
                || (lower == "rrr" && replay_cmd == "mlogit")
                || (lower == "hr" && replay_cmd == "stcox"))
        {
            display.eform = true;
        } else if arg.is_none()
            && ((lower == "coef" && replay_cmd == "logistic")
                || (lower == "nohr" && replay_cmd == "stcox"))
        {
            display.eform = false;
        } else if lower == "eform" {
            let has_arg = arg.as_deref().is_some_and(|a| !a.trim().is_empty());
            if replay_cmd == "glm" {
                if has_arg {
                    return Err(SessionError::runtime(198, "option eform() not allowed"));
                }
                display.eform = true;
            } else if matches!(
                replay_cmd,
                "regress"
                    | "areg"
                    | "reghdfe"
                    | "ivregress"
                    | "ivreg"
                    | "ivreg2"
                    | "ivreghdfe"
                    | "xtivreg2"
                    | "newey"
                    | "rreg"
                    | "qreg"
                    | "sqreg"
                    | "bsqreg"
                    | "iqreg"
                    | "prais"
                    | "ml"
            ) {
                if !has_arg {
                    return Err(SessionError::runtime(
                        198,
                        "option eform() requires an argument",
                    ));
                }
                if let Some(a) = arg.as_deref() {
                    let clean = a.trim().trim_matches('"').trim();
                    if !clean.is_empty() {
                        eform_title = Some(clean.to_string());
                    }
                }
                display.eform = true;
            } else {
                return Err(SessionError::option_not_allowed(&name));
            }
        } else if lower.len() >= 5 && "coeflegend".starts_with(&lower) && arg.is_none() {
            if saw_coeflegend {
                return Err(SessionError::runtime(
                    198,
                    "option coeflegend specified more than once",
                ));
            }
            saw_coeflegend = true;
        } else if matches!(lower.as_str(), "cformat" | "pformat" | "sformat") {
            let raw = arg.as_deref().unwrap_or("").trim();
            if !raw.is_empty() && !is_valid_stata_numfmt(raw) {
                return Err(SessionError::runtime(7, format!("invalid format {raw}")));
            }
        } else if lower == "noci" && arg.is_none() {
            saw_noci = true;
        } else if lower == "nopvalues" && arg.is_none() {
            saw_nopvalues = true;
        } else if matches!(lower.as_str(), "baselevels" | "allbaselevels") && arg.is_none() {
            saw_baselevels = true;
        } else if lower == "nobaselevels" && arg.is_none() {
            saw_nobaselevels = true;
        } else if lower == "omitted" && arg.is_none() {
            saw_omitted = true;
        } else if lower == "noomitted" && arg.is_none() {
            saw_noomitted = true;
        } else if (arg.is_none()
            && (matches!(lower.as_str(), "noemptycells" | "emptycells" | "nolstretch")
                || (lower == "beta" && replay_cmd == "regress")
                || (matches!(lower.as_str(), "first" | "ffirst" | "small")
                    && matches!(
                        replay_cmd,
                        "ivreg2" | "ivreghdfe" | "xtivreg2" | "ivregress"
                    ))))
            || (matches!(lower.as_str(), "fvwrap" | "fvwrapon") && arg.is_some())
        {
        } else {
            return Err(SessionError::option_not_allowed(&name));
        }
    }

    if saw_noci && saw_nopvalues {
        return Err(SessionError::runtime(
            198,
            "options noci and nopvalues may not be combined",
        ));
    }
    if saw_baselevels && saw_nobaselevels {
        return Err(SessionError::runtime(
            198,
            "options baselevels and nobaselevels may not be combined",
        ));
    }
    if saw_omitted && saw_noomitted {
        return Err(SessionError::runtime(
            198,
            "options omitted and noomitted may not be combined",
        ));
    }

    if let Some(est) = session.active_estimation().cloned() {
        session.r_returns_mut().clear();
        est.replay_display_as(session, replay_cmd, level, display)?;
        if display.notable {
            session.r_returns_mut().clear();
        } else if replay_cmd == "proportion" || session.r_returns().get_matrix("table").is_none() {
            let mut synced = est;
            if let (Some(b_mat), Some(v_mat)) = (
                session.e_returns().get_matrix("b"),
                session.e_returns().get_matrix("V"),
            ) && b_mat.rows == 1
                && b_mat.values.len() == b_mat.cols
                && v_mat.rows == b_mat.cols
                && v_mat.cols == b_mat.cols
            {
                synced.b = b_mat.values.iter().map(matrix_cell_f64).collect();
                synced.v = v_mat.values.iter().map(matrix_cell_f64).collect();
                synced.stripes = b_mat.col_stripes.clone();
            }
            if let Some(df_val) = session.e_returns().get_scalar("df_r") {
                synced.scalars.insert("df_r".to_string(), df_val.clone());
                synced.use_t_dist = true;
            }
            if replay_cmd == "proportion" {
                let df_r = session
                    .e_returns()
                    .get_scalar("df_r")
                    .and_then(|s| match s {
                        StataScalar::Float(v) => Some(*v),
                        _ => None,
                    })
                    .unwrap_or(0.0);
                crate::estimation::mean::publish_proportion_r_table(
                    session,
                    &synced.stripes,
                    &synced.b,
                    &synced.v,
                    df_r,
                    level,
                    &prop_citype,
                    prop_percent,
                );
            } else {
                let mut table = synced.coefficient_table_with_eform(level, display.eform);
                adjust_replay_r_table(replay_cmd, &synced, &mut table);
                let k_eform = count_model_equations(&table.col_stripes) as f64;
                let shown = session.output_enabled();
                let r = session.r_returns_mut();
                r.clear();
                r.set_matrix("table", table);
                r.set_scalar("level", StataScalar::from_f64(level));
                r.set_scalar("k_eform", StataScalar::from_f64(k_eform));
                session.set_displayed_etable(Some(crate::session::DisplayedEtable::Estimation {
                    cmd: replay_cmd.to_string(),
                    level,
                    eform: display.eform,
                    eform_title: eform_title.clone(),
                    vsquish,
                    beta: false,
                    shown,
                    replayed_est: None,
                }));
            }
        }
    } else if display.notable {
        session.r_returns_mut().clear();
    } else {
        let shown = session.output_enabled();
        let opts_disp = format!(", level({level})");
        if !display.eform {
            crate::estimation::postest::exec_ereturn_display(session, &opts_disp)?;
        } else {
            crate::estimation::postest::exec_ereturn_display(session, &opts_disp)?;
            if let Some(mut table) = session.r_returns().get_matrix("table").cloned()
                && table.rows >= 9
            {
                let k = table.cols;
                for j in 0..k {
                    if table.col_stripes.get(j).is_some_and(|(eq, _)| eq == "/") {
                        continue;
                    }
                    let b = matrix_cell_f64(&table.values[j]);
                    let se = matrix_cell_f64(&table.values[k + j]);
                    let ll = matrix_cell_f64(&table.values[4 * k + j]);
                    let ul = matrix_cell_f64(&table.values[5 * k + j]);
                    if b.is_finite() {
                        let eb = b.exp();
                        table.values[j] = MatrixCell::Finite(eb);
                        if se.is_finite() {
                            table.values[k + j] = MatrixCell::Finite(eb * se);
                        }
                        if ll.is_finite() {
                            table.values[4 * k + j] = MatrixCell::Finite(ll.exp());
                        }
                        if ul.is_finite() {
                            table.values[5 * k + j] = MatrixCell::Finite(ul.exp());
                        }
                        table.values[8 * k + j] = MatrixCell::Finite(1.0);
                    }
                }
                session.r_returns_mut().set_matrix("table", table);
            }
        }
        session.set_displayed_etable(Some(crate::session::DisplayedEtable::Estimation {
            cmd: replay_cmd.to_string(),
            level,
            eform: display.eform,
            eform_title,
            vsquish,
            beta: false,
            shown,
            replayed_est: None,
        }));
    }

    if saw_coeflegend
        && !display.notable
        && session.output_enabled()
        && let Some(b_mat) = session.e_returns().get_matrix("b").cloned()
    {
        let multi_eq = b_mat
            .col_stripes
            .iter()
            .map(|(eq, _)| eq.as_str())
            .filter(|eq| !eq.is_empty())
            .collect::<std::collections::HashSet<_>>()
            .len()
            > 1;
        for (idx, (eq, name)) in b_mat.col_stripes.iter().enumerate() {
            let val = matrix_cell_f64(&b_mat.values[idx]);
            let legend = if multi_eq && !eq.is_empty() {
                format!("_b[{eq}:{name}]")
            } else {
                format!("_b[{name}]")
            };
            session.write_output_line(&format!("{name:>12} | {val:>11.6}  {legend}"));
        }
    }

    Ok(())
}

fn count_model_equations(stripes: &[(String, String)]) -> usize {
    let mut seen: Vec<&str> = Vec::new();
    for (eq, _) in stripes {
        if matches!(
            eq.as_str(),
            "/" | "sigma_u" | "sigma_e" | "lnsigma" | "_diparm1" | "_diparm2"
        ) {
            continue;
        }
        if !seen.contains(&eq.as_str()) {
            seen.push(eq.as_str());
        }
    }
    seen.len().max(1)
}

/// Apply Stata's non-Wald `r(table)` transformations for ancillary variance/scale/dispersion
/// parameters (`/:var(...)`, `/lnalpha`, `/lnsig2u`, and `xtreg, mle` `sigma_u`/`sigma_e` +
/// `_diparm2:rho`).
fn adjust_replay_r_table(
    replay_cmd: &str,
    synced: &crate::estimation::result::EstimationResult,
    table: &mut crate::session::StataMatrix,
) {
    use statrs::distribution::{Continuous, ContinuousCDF, Normal};

    let k = table.cols;
    if table.rows < 9 || k == 0 {
        return;
    }

    let apply_log_scale_ci =
        |table: &mut crate::session::StataMatrix, j: usize, b: f64, v_jj: f64| {
            let cols = table.cols;
            table.values[2 * cols + j] = MatrixCell::Missing(crate::session::StataMissing::B);
            table.values[3 * cols + j] = MatrixCell::Missing(crate::session::StataMissing::B);
            let crit = match table.values[7 * cols + j] {
                MatrixCell::Finite(c) if c.is_finite() => Some(c),
                _ => None,
            };
            if b > 0.0
                && b.is_finite()
                && v_jj > 0.0
                && v_jj.is_finite()
                && let Some(c) = crit
            {
                let step = c * v_jj.sqrt() / b;
                table.values[4 * cols + j] = MatrixCell::Finite(b * (-step).exp());
                table.values[5 * cols + j] = MatrixCell::Finite(b * step.exp());
            } else {
                table.values[4 * cols + j] = MatrixCell::Missing(crate::session::StataMissing::Dot);
                table.values[5 * cols + j] = MatrixCell::Missing(crate::session::StataMissing::Dot);
            }
        };

    for j in 0..k {
        let Some((eq, cname)) = table.col_stripes.get(j).cloned() else {
            continue;
        };
        if eq == "/" {
            if cname.starts_with("var(") {
                let b = synced.b.get(j).copied().unwrap_or(f64::NAN);
                let v_jj = synced.v.get(j * k + j).copied().unwrap_or(f64::NAN);
                apply_log_scale_ci(table, j, b, v_jj);
            } else if matches!(cname.as_str(), "lnalpha" | "lnsig2u") {
                table.values[2 * k + j] = MatrixCell::Missing(crate::session::StataMissing::B);
                table.values[3 * k + j] = MatrixCell::Missing(crate::session::StataMissing::B);
            }
        }
    }

    // `xtreg, mle`: `sigma_u:_cons` and `sigma_e:_cons` use `.b` z/p with log-scale CIs, plus an
    // appended `_diparm2:rho` column using delta-method SE and probit-transformed CI.
    if replay_cmd == "xtreg"
        && let (Some(idx_u), Some(idx_e)) = (
            table
                .col_stripes
                .iter()
                .position(|(eq, cn)| eq == "sigma_u" && cn == "_cons"),
            table
                .col_stripes
                .iter()
                .position(|(eq, cn)| eq == "sigma_e" && cn == "_cons"),
        )
    {
        let su = synced.b.get(idx_u).copied().unwrap_or(f64::NAN);
        let se = synced.b.get(idx_e).copied().unwrap_or(f64::NAN);
        let v_uu = synced.v.get(idx_u * k + idx_u).copied().unwrap_or(f64::NAN);
        let v_ee = synced.v.get(idx_e * k + idx_e).copied().unwrap_or(f64::NAN);
        let v_ue = synced.v.get(idx_u * k + idx_e).copied().unwrap_or(f64::NAN);
        apply_log_scale_ci(table, idx_u, su, v_uu);
        apply_log_scale_ci(table, idx_e, se, v_ee);

        let crit_cell = table.values[7 * k + idx_e];
        let crit = match crit_cell {
            MatrixCell::Finite(c) if c.is_finite() => Some(c),
            _ => None,
        };
        let denom = su * su + se * se;
        let rho = if su.is_finite() && se.is_finite() && denom > 0.0 {
            su * su / denom
        } else {
            f64::NAN
        };
        let se_rho = if su > 0.0
            && se > 0.0
            && denom > 0.0
            && v_uu.is_finite()
            && v_ee.is_finite()
            && v_ue.is_finite()
        {
            let d2 = denom * denom;
            let g_su = 2.0 * su * se * se / d2;
            let g_se = -2.0 * su * su * se / d2;
            let var_rho = g_su * g_su * v_uu + g_se * g_se * v_ee + 2.0 * g_su * g_se * v_ue;
            if var_rho.is_finite() && var_rho > 0.0 {
                var_rho.sqrt()
            } else {
                f64::NAN
            }
        } else {
            f64::NAN
        };
        let (ll_rho, ul_rho) = if rho > 0.0
            && rho < 1.0
            && se_rho.is_finite()
            && se_rho > 0.0
            && let Some(c) = crit
            && let Ok(std_norm) = Normal::new(0.0, 1.0)
        {
            let p0 = std_norm.inverse_cdf(rho);
            let phi = std_norm.pdf(p0);
            if phi > 0.0 && phi.is_finite() {
                let half = c * se_rho / phi;
                (std_norm.cdf(p0 - half), std_norm.cdf(p0 + half))
            } else {
                (f64::NAN, f64::NAN)
            }
        } else {
            (f64::NAN, f64::NAN)
        };
        let to_cell = |v: f64| {
            if v.is_finite() {
                MatrixCell::Finite(v)
            } else {
                MatrixCell::Missing(crate::session::StataMissing::Dot)
            }
        };
        let new_col = [
            to_cell(rho),
            to_cell(se_rho),
            MatrixCell::Missing(crate::session::StataMissing::B),
            MatrixCell::Missing(crate::session::StataMissing::B),
            to_cell(ll_rho),
            to_cell(ul_rho),
            MatrixCell::Missing(crate::session::StataMissing::Dot),
            crit_cell,
            MatrixCell::Finite(0.0),
        ];
        let old_cols = table.cols;
        let new_cols = old_cols + 1;
        let mut new_vals = Vec::with_capacity(table.rows * new_cols);
        for (r_idx, col_val) in new_col.into_iter().enumerate() {
            let row_start = r_idx * old_cols;
            new_vals.extend_from_slice(&table.values[row_start..row_start + old_cols]);
            new_vals.push(col_val);
        }
        table.cols = new_cols;
        table
            .col_stripes
            .push(("_diparm2".to_string(), "rho".to_string()));
        table.values = new_vals;
    }
}

fn backfill_replay_r_table(
    session: &mut StataSession,
    replay_cmd: &str,
    forwarded_opts: &str,
) -> Result<(), SessionError> {
    use crate::estimation::result::{
        DisplayOption, abbreviated_display_option, is_level_option, parse_level_option,
    };
    use crate::runtime::ado_loader::{OptionToken, split_option_tokens};

    if matches!(
        replay_cmd,
        "anova"
            | "margins"
            | "pwcompare"
            | "contrast"
            | "mixed"
            | "xtmixed"
            | "meta"
            | "meta regress"
    ) {
        return Ok(());
    }
    if session.r_returns().get_matrix("table").is_some() {
        return Ok(());
    }
    let Some(mut synced) = session.active_estimation().cloned() else {
        return Ok(());
    };
    let mut level = crate::runtime::ado_spine::confidence_level(session);
    let mut eform = false;
    let mut notable = false;
    for OptionToken { name, arg, .. } in split_option_tokens(forwarded_opts) {
        let lower = name.to_ascii_lowercase();
        if is_level_option(&lower) {
            level = parse_level_option(arg.as_deref())?;
        } else if let Some(DisplayOption::NoTable) = abbreviated_display_option(&lower)
            && arg.is_none()
        {
            notable = true;
        } else if matches!(lower.as_str(), "or" | "irr" | "rrr" | "hr" | "eform") {
            eform = true;
        } else if matches!(lower.as_str(), "coef" | "nohr") {
            eform = false;
        }
    }
    if notable {
        session.r_returns_mut().clear();
        return Ok(());
    }
    if let (Some(b_mat), Some(v_mat)) = (
        session.e_returns().get_matrix("b"),
        session.e_returns().get_matrix("V"),
    ) && b_mat.rows == 1
        && b_mat.values.len() == b_mat.cols
        && v_mat.rows == b_mat.cols
        && v_mat.cols == b_mat.cols
    {
        synced.b = b_mat.values.iter().map(matrix_cell_f64).collect();
        synced.v = v_mat.values.iter().map(matrix_cell_f64).collect();
        synced.stripes = b_mat.col_stripes.clone();
    }
    if let Some(df_val) = session.e_returns().get_scalar("df_r") {
        synced.scalars.insert("df_r".to_string(), df_val.clone());
        synced.use_t_dist = true;
    }
    let mut table = synced.coefficient_table_with_eform(level, eform);
    adjust_replay_r_table(replay_cmd, &synced, &mut table);
    let k_eform = count_model_equations(&table.col_stripes) as f64;
    let shown = session.output_enabled();
    let r = session.r_returns_mut();
    r.clear();
    r.set_matrix("table", table);
    r.set_scalar("level", StataScalar::from_f64(level));
    r.set_scalar("k_eform", StataScalar::from_f64(k_eform));
    session.set_displayed_etable(Some(crate::session::DisplayedEtable::Estimation {
        cmd: replay_cmd.to_string(),
        level,
        eform,
        eform_title: None,
        vsquish: false,
        beta: false,
        shown,
        replayed_est: None,
    }));
    Ok(())
}

fn exec_estimates_drop(session: &mut StataSession, args: &[&str]) -> Result<(), SessionError> {
    if args.is_empty() {
        return Err(SessionError::syntax(
            "estimates drop requires at least one name",
        ));
    }
    if args.len() == 1 && (args[0] == "_all" || args[0] == "*") {
        return exec_estimates_clear(session);
    }

    // Expand Stata wildcards (`*`, `?`) against stored names in insertion order and validate
    // atomically before mutating.
    let existing = session.stored_estimate_names().to_vec();
    let mut to_drop: Vec<String> = Vec::new();
    for &pat in args {
        let mut matched_any = false;
        for name in &existing {
            if crate::commands::wildcard_match(pat, name) {
                matched_any = true;
                if !to_drop.contains(name) {
                    to_drop.push(name.clone());
                }
            }
        }
        if !matched_any {
            return Err(SessionError::runtime(
                111,
                format!("estimation result {pat} not found"),
            ));
        }
    }

    for name in &to_drop {
        let var_name = session
            .remove_stored_estimate(name)
            .map_or_else(|| format!("_est_{name}"), |s| s.effective_sample_var());
        session.dataset_mut().remove_stored_sample(name);
        remove_sample_variable(session, &var_name);
    }
    post_dropped_names(session, &to_drop);
    Ok(())
}

/// Black-box Stata 19.5: `c(changed)` stays 0 when the variable of a stored sample comes or goes.
pub(crate) fn with_changed_flag_kept<T>(
    session: &mut StataSession,
    run: impl FnOnce(&mut StataSession) -> T,
) -> T {
    let was_dirty = session.dataset().is_dirty();
    let result = run(session);
    if !was_dirty {
        session.dataset_mut().mark_clean();
    }
    result
}

fn remove_sample_variable(session: &mut StataSession, var_name: &str) {
    with_changed_flag_kept(session, |session| {
        let _ = session.dataset_mut().remove_variable(var_name);
    });
}

fn exec_estimates_clear(session: &mut StataSession) -> Result<(), SessionError> {
    let names: Vec<String> = session.stored_estimate_names().to_vec();
    let sample_vars: Vec<String> = session
        .stored_estimates()
        .values()
        .map(StoredEstimateSlot::effective_sample_var)
        .collect();
    for var_name in &sample_vars {
        remove_sample_variable(session, var_name);
    }
    session.dataset_mut().clear_stored_samples();
    session.clear_stored_estimates();
    post_dropped_names(session, &names);
    Ok(())
}

/// Black-box Stata 19.5 after `estimates drop` / `estimates clear`: `r()` holds only
/// `r(names)`, the dropped sets (absent when nothing was stored), and active results that
/// came from a dropped set lose `e(_estimates_name)` (`e()` itself stays).
fn post_dropped_names(session: &mut StataSession, dropped: &[String]) {
    let r = session.r_returns_mut();
    r.clear();
    if !dropped.is_empty() {
        r.set_macro("names", dropped.join(" "));
    }
    let active = session
        .e_returns()
        .get_macro("_estimates_name")
        .map(str::to_string);
    if active.is_some_and(|a| dropped.contains(&a)) {
        session.e_returns_mut().macros.remove("_estimates_name");
        if let Some(mut est) = session.active_estimation().cloned() {
            est.macros.remove("_estimates_name");
            let generation = session.estimation_generation();
            let preserved = session
                .test_constraints()
                .filter(|tc| tc.generation == generation)
                .cloned();
            session.set_active_estimation(Some(est));
            if let Some(mut tc) = preserved {
                tc.generation = session.estimation_generation();
                session.set_test_constraints(Some(tc));
            }
        }
    }
}

fn exec_estimates_dir(session: &mut StataSession, args: &[&str]) -> Result<(), SessionError> {
    let existing = session.stored_estimate_names().to_vec();
    let names: Vec<String> = if args.is_empty() || (args.len() == 1 && args[0] == "*") {
        existing
    } else {
        let mut selected = Vec::new();
        for &pat in args {
            let mut matched_any = false;
            for name in &existing {
                if crate::commands::wildcard_match(pat, name) {
                    matched_any = true;
                    if !selected.contains(name) {
                        selected.push(name.clone());
                    }
                }
            }
            if !matched_any {
                return Err(SessionError::runtime(
                    111,
                    format!("estimation result {pat} not found"),
                ));
            }
        }
        selected
    };
    session.r_returns_mut().clear();
    if !names.is_empty() {
        // An empty store posts no `r(names)` at all (Stata 19.5).
        session.r_returns_mut().set_macro("names", names.join(" "));
    }
    if !names.is_empty() {
        let rule = "-".repeat(64);
        let sep = format!("{}+{}", "-".repeat(13), "-".repeat(50));
        session.write_output_line("");
        session.write_output_line(&rule);
        session.write_output_line("             |           Dependent  Number of        ");
        session.write_output_line("        Name | Command    variable     param.  Title ");
        session.write_output_line(&sep);
        for name in &names {
            if let Some(slot) = session.stored_estimates().get(name) {
                let cmd = slot.e_returns.get_macro("cmd").unwrap_or("");
                let depvar = slot.e_returns.get_macro("depvar").unwrap_or("");
                let n_param = slot.e_returns.get_matrix("b").map(|m| m.cols).unwrap_or(0);
                let title = slot
                    .e_returns
                    .get_macro("_estimates_title")
                    .or_else(|| slot.e_returns.get_macro("title"))
                    .unwrap_or("");
                session.write_output_line(&format!(
                    "{name:>12} | {cmd:<8} {depvar:>10}{n_param:>11}  {title}"
                ));
            }
        }
        session.write_output_line(&rule);
    }
    Ok(())
}

/// The two cells of a physical `_est_<name>` besides the missing ones.
const IN_SAMPLE: PackedByte = PackedByte::finite(1);
const OUT_OF_SAMPLE: PackedByte = PackedByte::finite(0);

/// The cells of a numeric `_est_<name>`, `None` when one is neither 0 nor 1 nor missing.
fn sample_cells(column: &ColumnData) -> Option<Vec<PackedByte>> {
    if let ColumnData::Byte(cells) = column {
        let cells = cells.as_slice();
        let allowed =
            |cell: &PackedByte| *cell == IN_SAMPLE || *cell == OUT_OF_SAMPLE || cell.is_missing();
        return cells.iter().all(allowed).then(|| cells.to_vec());
    }
    (0..column.len())
        .map(|row| match column.get_num(row) {
            Some(StataNum::Finite(0.0)) => Some(OUT_OF_SAMPLE),
            Some(StataNum::Finite(1.0)) => Some(IN_SAMPLE),
            Some(StataNum::Missing(tag)) => Some(PackedByte::missing(tag)),
            _ => None,
        })
        .collect()
}

/// Store `e_returns` (and the fitted results, if any) under `name` with estimation sample
/// `mask` as `estimates store` does, including the `_est_<name>` variable. Used by commands
/// that save auxiliary results (`ivreg2, savefirst`).
pub(crate) fn store_named_results(
    session: &mut StataSession,
    name: &str,
    mut e_returns: crate::session::ReturnStore,
    estimation: Option<EstimationResult>,
    mask: Vec<bool>,
) -> Result<(), SessionError> {
    e_returns.set_macro("_estimates_name", name.to_string());
    // If overwriting an existing slot that held a custom physical sample variable (e.g. from
    // `_estimates hold m, estimates varname(custom_v)`), drop that superseded variable so it is
    // not orphaned (matching black-box Stata 19.5).
    // Black-box Stata 19.5: `estimates store` never marks the dataset as changed (`c(changed)`
    // stays 0 even when `_est_<name>` is added or replaced, including on an empty dataset).
    let was_dirty = session.dataset().is_dirty();
    if let Some(old_var) = session
        .stored_estimates()
        .get(name)
        .map(StoredEstimateSlot::effective_sample_var)
        && old_var != format!("_est_{name}")
    {
        let _ = session.dataset_mut().remove_variable(&old_var);
    }
    session.set_stored_estimate_sample(name, mask.clone())?;
    sync_est_sample_var(session, name, &mask)?;
    if !was_dirty {
        session.dataset_mut().mark_clean();
    }
    session.store_estimate_slot(StoredEstimateSlot {
        name: name.to_string(),
        e_returns,
        estimation,
        sample_var: None,
    });
    Ok(())
}

/// Drop the stored results `name` (and its sample variable) if present, without touching
/// `r()`: used by commands that discard auxiliary results (`ivreg2, first`).
pub(crate) fn drop_named_results(session: &mut StataSession, name: &str) {
    let Some(slot) = session.remove_stored_estimate(name) else {
        return;
    };
    session.dataset_mut().remove_stored_sample(name);
    remove_sample_variable(session, &slot.effective_sample_var());
}

fn sync_est_sample_var(
    session: &mut StataSession,
    name: &str,
    mask: &[bool],
) -> Result<(), SessionError> {
    let cells = mask
        .iter()
        .map(|&in_sample| PackedByte::finite(i8::from(in_sample)))
        .collect();
    let var_name = format!("_est_{name}");
    sync_est_sample_cells_var(session, &var_name, cells)?;
    crate::estimation::outreg::move_stored_sample_last(session, name)
}

/// Materialize (or overwrite) the physical `byte` sample variable `var_name` from its cells.
fn sync_est_sample_cells_var(
    session: &mut StataSession,
    var_name: &str,
    cells: Vec<PackedByte>,
) -> Result<(), SessionError> {
    let col = ColumnData::Byte(PackedCol::from_vec_with_hint(cells, None));
    if session.dataset().variable_index(var_name).is_some() {
        session.dataset_mut().replace_variable_data(var_name, col)?;
        session
            .dataset_mut()
            .set_variable_label(var_name, Some(EST_SAMPLE_LABEL.to_string()))?;
        session
            .dataset_mut()
            .set_variable_format(var_name, "%8.0g")?;
    } else {
        let mut var = StataVariable::new(var_name.to_string(), col);
        var.display_format = "%8.0g".to_string();
        var.label = Some(EST_SAMPLE_LABEL.to_string());
        session.dataset_mut().add_variable(var)?;
    }
    Ok(())
}

// =============================================================================================
// `estimates save` / `estimates use` (`.ster` files under the workspace-root policy)
// =============================================================================================
//
// Rustata writes its own `.ster` container (JSON): every saved slot keeps the complete `e()`
// store and, when available, the fitted design used by `predict`. Black-box Stata 19.5:
// - `estimates save f` appends `.ster` when `f` has no extension; an existing file without
//   `replace`/`append` is `r(602)`, a missing directory `r(603)`, no active results `r(301)`;
//   `append` adds another result set (read back with `estimates use f, number(#)`).
// - `estimates use f [, number(#)]`: a missing file is `r(601)`, `number(0)` `r(125)`, a number
//   beyond the sets in the file `r(111)`. The loaded results are unnamed (no
//   `e(_estimates_name)`), `e(sample)` is empty (no observation is in it) and `r()` is left
//   as it was.

const STER_FORMAT: &str = "rustata-ster";
const STER_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct SterFile {
    format: String,
    version: u32,
    estimates: Vec<SterEntry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SterEntry {
    e_returns: crate::session::ReturnStore,
    /// The fitted [`EstimationResult`] as JSON with NaN-safe `b` / `v` (`null` = missing).
    #[serde(default)]
    estimation: Option<serde_json::Value>,
    /// Those of the names of `e(b)`.
    #[serde(default, skip_serializing_if = "NameNotes::is_unknown")]
    notes: NameNotes,
}

/// Not for a fit with group effects: black-box Stata 19.5 does not predict them from loaded results
/// (`areg` `r(111)`, `mixed` `r(459)`, `xtreg` all missing), since `e(sample)` is empty. That is
/// why the file does without the sample, which would be nearly all of it.
fn encode_estimation(est: &EstimationResult) -> Option<serde_json::Value> {
    if est.absorbed_fe.iter().any(|fe| !fe.group_values.is_empty()) {
        return None;
    }
    let mut saved = est.clone();
    saved.esample = Vec::new();
    if saved.design.aliases.is_none()
        && let Some(snap) = &est.design.alias_snapshot
    {
        saved.design.aliases =
            crate::estimation::estimability::DesignAliases::compute_from_snapshot(
                &crate::estimation::margins::estimability_design(est),
                snap,
            );
    }
    serde_json::to_value(&saved).ok()
}

fn decode_estimation(mut value: serde_json::Value) -> Option<EstimationResult> {
    let obj = value.as_object_mut()?;
    let take = |obj: &mut serde_json::Map<String, serde_json::Value>, key: &str| -> Vec<f64> {
        let out = obj
            .get(key)
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| v.as_f64().unwrap_or(f64::NAN))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        obj.insert(
            key.to_string(),
            serde_json::Value::Array(vec![serde_json::Value::from(0.0); out.len()]),
        );
        out
    };
    let b = take(obj, "b");
    let v = take(obj, "v");
    let mut est: EstimationResult = serde_json::from_value(value).ok()?;
    est.b = b;
    est.v = v;
    Some(est)
}

/// `f` with `.ster` appended when it has no extension.
fn ster_path(raw: &str) -> std::path::PathBuf {
    let unquoted = crate::runtime::macros::unquote_stata_literal(raw.trim()).to_string();
    let path = std::path::PathBuf::from(&unquoted);
    if path.extension().is_some() {
        path
    } else {
        std::path::PathBuf::from(format!("{unquoted}.ster"))
    }
}

fn read_ster(session: &StataSession, path: &std::path::Path) -> Result<SterFile, SessionError> {
    let bytes = if let Some(mem_fs) = session.memory_fs() {
        let resolved = session.resolve_read_path(path)?;
        mem_fs
            .read_bytes(&resolved)
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => {
                    SessionError::runtime(601, format!("file {} not found", path.display()))
                }
                _ => SessionError::IoError {
                    message: format!("could not read {}: {err}", path.display()),
                    rc: 603,
                },
            })?
    } else {
        use std::io::Read as _;
        let mut opened = session
            .open_read_confined(&session.lexical_path(path))
            .map_err(|err| crate::session::confined_open_error(&err, path))?;
        let mut bytes = Vec::new();
        opened
            .file
            .read_to_end(&mut bytes)
            .map_err(|err| SessionError::IoError {
                message: format!("could not read {}: {err}", path.display()),
                rc: 603,
            })?;
        bytes
    };
    let parsed: SterFile = serde_json::from_slice(&bytes).map_err(|_| {
        SessionError::runtime(610, format!("file {} not Stata format", path.display()))
    })?;
    if parsed.format != STER_FORMAT || parsed.version != STER_VERSION {
        return Err(SessionError::runtime(
            610,
            format!("file {} not Stata format", path.display()),
        ));
    }
    Ok(parsed)
}

fn exec_estimates_save(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let mut replace = false;
    let mut append = false;
    for opt in opts {
        match opt.name.to_ascii_lowercase().as_str() {
            "replace" if opt.arg.is_none() => replace = true,
            "append" if opt.arg.is_none() => append = true,
            _ => {
                return Err(SessionError::option_not_allowed(&opt.name));
            }
        }
    }
    if replace && append {
        return Err(SessionError::syntax(
            "options replace and append may not be combined",
        ));
    }
    let [raw] = args else {
        return Err(SessionError::syntax("estimates save requires one filename"));
    };
    let has_active = session
        .e_returns()
        .macros
        .get("cmd")
        .is_some_and(|c| !c.is_empty())
        || session
            .active_estimation()
            .is_some_and(|est| !est.cmd.is_empty());
    if !has_active {
        return Err(SessionError::runtime(301, "last estimates not found"));
    }
    let path = ster_path(raw);
    let mut file = SterFile {
        format: STER_FORMAT.to_string(),
        version: STER_VERSION,
        estimates: Vec::new(),
    };
    let lexical = session.resolve_write_path(&path)?;
    if append
        && (if session.is_virtual_fs() {
            session.fs_exists(&lexical)
        } else {
            std::fs::symlink_metadata(&lexical).is_ok()
        })
    {
        file = read_ster(session, &path)?;
    }
    file.estimates.push(SterEntry {
        e_returns: session.e_returns().clone(),
        estimation: session.active_estimation().and_then(encode_estimation),
        notes: fit_notes(session, &[]),
    });
    let bytes = serde_json::to_vec(&file).map_err(|err| SessionError::IoError {
        message: format!("could not encode {}: {err}", path.display()),
        rc: 603,
    })?;
    if let Some(mem_fs) = session.memory_fs() {
        mem_fs
            .write_bytes(&lexical, &bytes, replace || append, false)
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    SessionError::runtime(602, format!("file {} already exists", path.display()))
                }
                _ => SessionError::IoError {
                    message: format!("could not write {}: {err}", path.display()),
                    rc: 603,
                },
            })?;
        session.write_output_line(&format!("file {} saved", path.display()));
        return Ok(());
    }
    let target = session.lexical_path(&path);
    let (dir, name) = session.open_parent_confined(&target).map_err(|err| {
        if err.io_kind() == Some(std::io::ErrorKind::NotFound) {
            SessionError::IoError {
                message: format!("file {} could not be opened", path.display()),
                rc: 603,
            }
        } else {
            crate::session::confined_open_error(&err, &path)
        }
    })?;
    dir.write_atomically(&name, &bytes, replace || append)
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::AlreadyExists => {
                SessionError::runtime(602, format!("file {} already exists", path.display()))
            }
            _ => SessionError::IoError {
                message: format!("could not write {}: {err}", path.display()),
                rc: 603,
            },
        })?;
    session.write_output_line(&format!("file {} saved", path.display()));
    Ok(())
}

fn exec_estimates_use(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let mut number: i64 = 1;
    for opt in opts {
        let lower = opt.name.to_ascii_lowercase();
        if lower.len() >= 3 && "number".starts_with(&lower) {
            let arg = opt.arg.as_deref().map(str::trim).unwrap_or_default();
            number = arg
                .parse::<i64>()
                .map_err(|_| SessionError::syntax(format!("number({arg}) invalid")))?;
        } else {
            return Err(SessionError::option_not_allowed(&opt.name));
        }
    }
    let [raw] = args else {
        return Err(SessionError::syntax("estimates use requires one filename"));
    };
    if number < 1 {
        return Err(SessionError::runtime(125, "number() must be positive"));
    }
    let path = ster_path(raw);
    let file = read_ster(session, &path)?;
    let idx = usize::try_from(number - 1).unwrap_or(usize::MAX);
    let Some(entry) = file.estimates.into_iter().nth(idx) else {
        return Err(SessionError::runtime(
            111,
            format!("estimation result {number} not found in {}", path.display()),
        ));
    };
    let mut e_returns = entry.e_returns;
    e_returns.macros.remove("_estimates_name");
    e_returns.is_from_file = true;
    if !entry.notes.is_unknown() {
        e_returns.fit_notes = entry.notes.clone().into();
    }
    let n_obs = session.dataset().n_obs();
    let mut estimation = entry.estimation.and_then(decode_estimation);
    if let Some(est) = estimation.as_mut() {
        est.macros.remove("_estimates_name");
        est.esample = vec![false; n_obs];
    }
    *session.e_returns_mut() = e_returns;
    session.set_active_estimation(estimation);
    session.set_e_sample(Some(vec![false; n_obs]))?;
    Ok(())
}

// =============================================================================================
// `estimates table`
// =============================================================================================
//
// Black-box Stata 19.5: `r(coef)` is `k x 2m` with columns `model:b model:var` over the union
// of the models' coefficients (`.z` where a model lacks a coefficient, `.b` for a factor base
// level, whose row is named `#bn.` when more than one model is tabulated); `r(stats)` holds the
// requested `stats()` (rows) per model (columns, `.z` when a model lacks the scalar). `r()` is
// replaced (`r(names)` lists the models). `star` together with `se`/`t`/`p` is `r(198)`, an
// unknown model `r(111)`, a `keep()`/`drop()` coefficient no model has `r(198)`.

struct TableModel {
    name: String,
    /// These are the last results, without a name. Their column is called `Active`.
    is_unnamed: bool,
    stripes: Vec<(String, String)>,
    b: Vec<f64>,
    var: Vec<f64>,
    notes: NameNotes,
    store: crate::session::ReturnStore,
}

impl TableModel {
    /// Why coefficient `j` has no estimate: `.b` is a base level, `.e` an empty cell, `.o` omitted.
    ///
    /// Black-box Stata 19.5: only a coefficient and variance of zero are replaced, and the names
    /// alone do not tell a base level from an empty one: levels named by hand are all empty.
    fn status(&self, j: usize) -> Option<StataMissing> {
        let term = self.stripes[j].1.as_str();
        if self.b[j] != 0.0 || !(self.var[j] == 0.0 || self.var[j].is_nan()) {
            return None;
        }
        if is_empty_over_cell(term) {
            return Some(StataMissing::E);
        }
        if term.contains('@') {
            return None;
        }
        // An interaction is omitted only if every part has a mark: `2.g#1o.h` is not.
        let marks: Vec<_> = term.split('#').map(level_marks).collect();
        let is_omitted =
            |(is_level, marks): &(bool, &str)| marks.contains('o') || (*is_level && *marks == "b");
        let has_level = marks.iter().any(|(is_level, _)| *is_level);
        if marks.iter().all(is_omitted) {
            let is_base = marks.iter().any(|(_, marks)| *marks == "b");
            return Some(match self.notes.get(term) {
                _ if !has_level => StataMissing::O,
                None | Some(FactorNote::Empty) => StataMissing::E,
                Some(FactorNote::Omitted) if !is_base => StataMissing::O,
                Some(_) => StataMissing::B,
            });
        }
        // `pwcompare, post` leaves no mark on a margin that cannot be estimated.
        let has_gaps = self.notes == NameNotes::Lost
            || matches!(self.store.get_macro("cmd"), Some("pwcompare" | "contrast"));
        (has_gaps && has_level && marks.len() == 1).then_some(StataMissing::E)
    }

    /// The name of the model in `r(names)`: results without a name are `.` there.
    fn listed_name(&self) -> &str {
        if self.is_unnamed { "." } else { &self.name }
    }
}

/// Whether a part of a term has a level, and its marks: `bno` in `1bno.g`, `o` in `co.x`.
fn level_marks(part: &str) -> (bool, &str) {
    let op = part.split_once('.').map_or("", |(op, _)| op);
    // `r2vs1o.g` is a contrast.
    if let Some((_, marks, _)) =
        level_parts(op.trim_start_matches(|c: char| c.is_ascii_lowercase()))
    {
        return (true, marks);
    }
    let marks = op.strip_prefix('c').unwrap_or(op);
    let end = marks.find(|c| !matches!(c, 'b' | 'n' | 'o'));
    (false, &marks[..end.unwrap_or(marks.len())])
}

/// The levels, the marks and the time-series operator of a factor term: `2vs1`, `bn` and `L` for
/// the `2vs1bnL` of `2vs1bnL.g`. `None` for other operators.
fn level_parts(op: &str) -> Option<(&str, &str, &str)> {
    let rest = op.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, 'v' | 's'));
    let lag = rest.trim_start_matches(['b', 'n', 'o']);
    let (levels, marks) = (
        &op[..op.len() - rest.len()],
        &rest[..rest.len() - lag.len()],
    );
    (levels.starts_with(|c: char| c.is_ascii_digit())).then_some((levels, marks, lag))
}

fn table_models(session: &StataSession, args: &[&str]) -> Result<Vec<TableModel>, SessionError> {
    let mut picked: Vec<(Option<String>, crate::session::ReturnStore, NameNotes)> = Vec::new();
    let active_name = || {
        let name = session.e_returns().get_macro("_estimates_name");
        name.filter(|name| !name.is_empty()).map(String::from)
    };
    let has_active = session.e_returns().get_matrix("b").is_some();
    if args.is_empty() {
        if !has_active {
            return Err(SessionError::runtime(301, "last estimates not found"));
        }
        let notes = fit_notes(session, &[]);
        picked.push((active_name(), session.e_returns().clone(), notes));
    } else {
        let names = session.stored_estimate_names().to_vec();
        for &pat in args {
            if pat == "." {
                if !has_active {
                    return Err(SessionError::runtime(301, "last estimates not found"));
                }
                // Black-box Stata 19.5: `M .` is one model if the last results are those of `M`.
                if !picked.iter().any(|(name, ..)| *name == active_name()) {
                    let notes = fit_notes(session, &[]);
                    picked.push((active_name(), session.e_returns().clone(), notes));
                }
                continue;
            }
            let pattern = if pat == "_all" { "*" } else { pat };
            let mut any = false;
            for name in &names {
                if crate::commands::wildcard_match(pattern, name) {
                    any = true;
                    if !picked.iter().any(|(n, ..)| n.as_ref() == Some(name))
                        && let Some(slot) = session.stored_estimates().get(name)
                    {
                        let store = slot.e_returns.clone();
                        let names = store.get_matrix("b").map(|b| &b.notes.cols);
                        let notes = names.filter(|notes| !notes.is_unknown());
                        let notes = notes.or(store.fit_notes.get()).cloned();
                        picked.push((Some(name.clone()), store, notes.unwrap_or_default()));
                    }
                }
            }
            if !any {
                return Err(SessionError::runtime(
                    111,
                    format!("estimation result {pat} not found"),
                ));
            }
        }
    }
    let mut out = Vec::new();
    for (name, store, notes) in picked {
        let is_unnamed = name.is_none();
        let name = name.unwrap_or_else(|| "Active".into());
        let b = store
            .get_matrix("b")
            .ok_or_else(|| SessionError::runtime(301, format!("{name}: e(b) not found")))?;
        let k = b.cols;
        let bvals: Vec<f64> = b.values.iter().map(matrix_cell_f64).collect();
        let var: Vec<f64> = match store.get_matrix("V") {
            Some(v) if v.rows == k && v.cols == k => (0..k)
                .map(|i| matrix_cell_f64(&v.values[i * k + i]))
                .collect(),
            _ => vec![f64::NAN; k],
        };
        out.push(TableModel {
            name,
            is_unnamed,
            stripes: b.col_stripes.clone(),
            b: bvals,
            var,
            notes,
            store,
        });
    }
    Ok(out)
}

pub(super) fn matrix_cell_f64(cell: &crate::session::MatrixCell) -> f64 {
    match cell {
        crate::session::MatrixCell::Finite(v) => *v,
        crate::session::MatrixCell::Missing(_) => f64::NAN,
    }
}

/// The canonical identity of a coefficient (base/omitted flags dropped).
fn term_identity(eq: &str, term: &str) -> (String, String) {
    let bare = |piece: &str| match piece.split_once('.') {
        Some((op, var)) => {
            let digits: String = op.chars().take_while(char::is_ascii_digit).collect();
            let rest = &op[digits.len()..];
            if digits.is_empty() {
                let kept: String = rest.chars().filter(|c| !matches!(c, 'o')).collect();
                if kept.is_empty() {
                    var.to_string()
                } else {
                    format!("{kept}.{var}")
                }
            } else {
                // `2vs1.g` keeps its levels, `1bn.g` and `1o.g` are `1.g`.
                let kept = rest.replace(['b', 'n', 'o'], "");
                format!("{digits}{kept}.{var}")
            }
        }
        None => piece.to_string(),
    };
    // `co.x@2o.g#1o.h` of `mean x, over(g h)` is `c.x@2.g#1.h`.
    let atom = |atom: &str| atom.split('@').map(bare).collect::<Vec<_>>().join("@");
    let atoms: Vec<String> = term.split('#').map(atom).collect();
    (eq.to_string(), atoms.join("#"))
}

/// Whether a coefficient has the name of a combination of `over()` groups without observations:
/// a level is marked, as in `co.x@2o.g#1o.h`.
fn is_empty_over_cell(term: &str) -> bool {
    let levels = term.split_once('@').filter(|_| term.starts_with("co."));
    let marked = |atom: &str| {
        let flags = atom.split_once('.').map(|(op, _)| op);
        flags.is_some_and(|op| op.starts_with(|c: char| c.is_ascii_digit()) && op.ends_with('o'))
    };
    levels.is_some_and(|(_, levels)| levels.split('#').any(marked))
}

/// The name of an `over()` group without the marks of an empty one.
pub(crate) fn over_union_name(term: &str) -> String {
    let unmarked = |piece: &str| match piece.split_once('.') {
        Some((op, var)) => format!("{}.{var}", op.replace('o', "")),
        None => piece.to_string(),
    };
    let atom = |atom: &str| atom.split('@').map(unmarked).collect::<Vec<_>>().join("@");
    term.split('#').map(atom).collect::<Vec<_>>().join("#")
}

fn status_text(status: StataMissing) -> &'static str {
    match status {
        StataMissing::B => "(base)",
        StataMissing::E => "(empty)",
        StataMissing::O => "(omitted)",
        _ => "",
    }
}

/// Marks the first level of each factor variable in the names of the rows as `bn`.
///
/// Black-box Stata 19.5: `1bn.g`, `2.g`, `1bn.g#0bn.h`, `2vs1bn.g`, `1bnL.g`. The level that comes
/// first has the mark wherever it is, unless it is the only level or one of them is a base. `L.g`
/// is a variable of its own.
fn mark_first_levels(rows: &mut [((String, String), String)]) {
    fn parts(atom: &str) -> Option<((&str, &str), &str, &str)> {
        let (op, var) = atom.split_once('.')?;
        let (levels, marks, lag) = level_parts(op)?;
        Some((
            (lag, var),
            levels,
            marks.strip_prefix("bn").unwrap_or(marks),
        ))
    }
    let names: Vec<String> = rows.iter().map(|(_, name)| name.clone()).collect();
    let atoms = || {
        names
            .iter()
            .flat_map(|name| name.split(['#', '@']))
            .filter_map(parts)
    };
    let mut first = HashMap::new();
    for (var, level, _) in atoms() {
        first.entry(var).or_insert((level, false));
    }
    let bases = atoms().filter(|(.., marks)| marks.contains('b'));
    let has_base: HashSet<_> = bases.map(|(var, ..)| var).collect();
    for (var, level, _) in atoms() {
        if let Some((first, is_marked)) = first.get_mut(&var) {
            *is_marked |= *first != level && !has_base.contains(&var);
        }
    }
    for ((_, row), name) in rows.iter_mut().zip(&names) {
        let marked = |piece: &str| {
            let atom = piece.trim_end_matches(['#', '@']);
            let Some((var, level, marks)) = parts(atom) else {
                return piece.to_string();
            };
            let mark = if first.get(&var) == Some(&(level, true)) {
                "bn"
            } else {
                ""
            };
            let end = &piece[atom.len()..];
            format!("{level}{mark}{marks}{}.{}{end}", var.0, var.1)
        };
        *row = name.split_inclusive(['#', '@']).map(marked).collect();
    }
}

/// The patterns that `i.g` of `keep()` or `drop()` stands for.
///
/// Black-box Stata 19.5: one for each level, in the order in which the levels first come in the
/// table, also in interactions and in other equations. Each is then looked up by itself, so `1.g`
/// and `2.g` can come from two equations, and a level that is only in an interaction is an error.
fn levels_of(pattern: &str, rows: &[((String, String), String)]) -> Vec<String> {
    let (eq, term) = pattern.split_at(pattern.rfind(':').map_or(0, |colon| colon + 1));
    let mut levels = Vec::new();
    if let Some(factor) = term.strip_prefix("i.") {
        let mut seen = HashSet::new();
        for atom in rows.iter().flat_map(|(_, name)| name.split(['#', '@'])) {
            if let Some((op, var)) = atom.split_once('.')
                && var == factor
                && let Some((level, _, "")) = level_parts(op)
                && !level.contains('v')
                && seen.insert(level)
            {
                levels.push(format!("{eq}{level}.{var}"));
            }
        }
    }
    if levels.is_empty() {
        levels.push(pattern.to_string());
    }
    levels
}

fn coef_pattern_matches(pattern: &str, eq: &str, term: &str) -> bool {
    // `/cut1` is the free parameter `cut1` of the equation `/` (black-box Stata 19.5).
    let (peq, pterm) = match (pattern.split_once(':'), pattern.strip_prefix('/')) {
        (Some((e, t)), _) => (Some(e), t),
        (None, Some(parameter)) => (Some("/"), parameter),
        (None, None) => (None, pattern),
    };
    if let Some(peq) = peq
        && !crate::commands::wildcard_match(peq, eq)
    {
        return false;
    }
    if pterm.is_empty() {
        return true;
    }
    let ident = term_identity(eq, term).1;
    if let Some(fv_var) = pterm
        .strip_prefix("i.")
        .or_else(|| pterm.strip_prefix("I."))
        && !fv_var.is_empty()
        && !ident.contains('#')
        && let Some((op, var)) = ident.split_once('.')
        && var == fv_var
        && !op.is_empty()
        && op
            .trim_start_matches('-')
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        return true;
    }
    crate::commands::wildcard_match(pterm, term) || crate::commands::wildcard_match(pterm, &ident)
}

fn lookup_fv_value_label(
    ds: &crate::dataset::StataDataset,
    var: &str,
    lvl_num: &str,
) -> (String, bool) {
    if let Ok(code) = lvl_num.parse::<i32>()
        && let Some(v) = ds.variable(var)
        && let Some(lbl_name) = v.value_label_name.as_deref()
        && let Some(lbl_map) = ds.value_labels().get(lbl_name)
        && let Some(text) = lbl_map.get(&code)
    {
        return (text.clone(), true);
    }
    (lvl_num.to_string(), false)
}

/// Split a factor-variable or factor-interaction stripe (`1b.g`, `1bn.g`, `2.g`, `1b.g#1.h`,
/// `2.g#c.x`, `1b.g#co.x`) into `(group_header, level_label, resolved_any_value_label)`.
/// Black-box Stata 19.5: `estimates table` resolves dataset value labels only for factor
/// variables present in the current active `e()`, omits continuous atoms (`c.x`/`co.x`) from
/// the level label while keeping `c.<var>` in the group header, and prints a single unlabelled
/// visible level inline (`1.kk`) unless `baselevels` is requested.
fn parse_fv_group_and_label(
    ds: &crate::dataset::StataDataset,
    term: &str,
    use_fvlabel: bool,
    active_fv_vars: &std::collections::BTreeSet<String>,
) -> Option<(String, String, bool)> {
    let mut group_parts: Vec<String> = Vec::new();
    let mut label_parts: Vec<String> = Vec::new();
    let mut saw_factor = false;
    let mut resolved_any_label = false;
    for atom in term.split('#') {
        let (lvl_raw, var) = atom.split_once('.')?;
        if var.is_empty() || lvl_raw.is_empty() {
            return None;
        }
        if lvl_raw.eq_ignore_ascii_case("c") || lvl_raw.eq_ignore_ascii_case("co") {
            group_parts.push(format!("c.{var}"));
            continue;
        }
        let mut digits_end = 0usize;
        for (i, ch) in lvl_raw.char_indices() {
            if ch.is_ascii_digit() || (i == 0 && ch == '-') {
                digits_end = i + ch.len_utf8();
            } else {
                break;
            }
        }
        if digits_end == 0 {
            return None;
        }
        let lvl_num = &lvl_raw[..digits_end];
        let flags = &lvl_raw[digits_end..];
        if !flags
            .chars()
            .all(|c| matches!(c, 'b' | 'n' | 'o' | 'B' | 'N' | 'O'))
        {
            return None;
        }
        saw_factor = true;
        group_parts.push(var.to_string());
        if use_fvlabel && active_fv_vars.contains(var) {
            let (lbl, has_vl) = lookup_fv_value_label(ds, var, lvl_num);
            resolved_any_label |= has_vl;
            label_parts.push(lbl);
        } else {
            label_parts.push(lvl_num.to_string());
        }
    }
    if !saw_factor {
        return None;
    }
    Some((
        group_parts.join("#"),
        label_parts.join("#"),
        resolved_any_label,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableStat {
    Se,
    T,
    P,
}

fn exec_estimates_table(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let res = exec_estimates_table_inner(session, args, opts);
    if res.is_err() {
        session.clear_displayed_etable();
    }
    res
}

fn is_stata_string_fmt(f_trim: &str) -> bool {
    let Some(body) = f_trim.strip_prefix('%') else {
        return false;
    };
    if let Some(s_body) = body.strip_suffix('s') {
        let w = s_body
            .strip_prefix('-')
            .or_else(|| s_body.strip_prefix('~'))
            .unwrap_or(s_body);
        if !w.is_empty()
            && w.bytes().all(|b| b.is_ascii_digit())
            && w.parse::<u32>().is_ok_and(|n| (1..=2045).contains(&n))
        {
            return true;
        }
    }
    false
}

/// Validate the modern Stata datetime format grammar (`%t[cCdwmqhy]<mask>` or `%tb<cal>:<mask>`).
fn is_modern_stata_datetime_mask(mask: &str) -> bool {
    const MODERN_TOKENS: &[&str] = &[
        "DAYNAME", "Dayname", "dayname", "Month", "month", "a.m.", "A.M.", ".sss", "JJJ", "jjj",
        "Mon", "mon", "Day", "day", ".ss", "Da", "da", "am", "AM", "CC", "cc", "YY", "yy", "NN",
        "nn", "DD", "dd", "WW", "ww", "HH", "Hh", "hH", "hh", "MM", "mm", "SS", "ss", ".s",
    ];
    let mut s = mask;
    while !s.is_empty() {
        if let Some(after_bang) = s.strip_prefix('!') {
            let mut chs = after_bang.chars();
            if chs.next().is_none() {
                return false;
            }
            s = chs.as_str();
            continue;
        }
        if let Some(matched) = MODERN_TOKENS.iter().find(|&&tok| s.starts_with(tok)) {
            s = &s[matched.len()..];
            continue;
        }
        let mut chs = s.chars();
        let Some(ch) = chs.next() else {
            break;
        };
        if matches!(
            ch,
            'q' | 'h' | '.' | ',' | ':' | '-' | '/' | '\\' | '_' | '+' | '\''
        ) {
            s = chs.as_str();
        } else {
            return false;
        }
    }
    true
}

/// Validate the legacy single-letter Stata datetime format grammar (disjoint from modern tokens
/// like `Month`/`HH`/`.`-seconds and modern-only separators `\`/`+`).
fn is_legacy_stata_datetime_mask(mask: &str) -> bool {
    let mut s = mask;
    while !s.is_empty() {
        if let Some(after_bang) = s.strip_prefix('!') {
            let mut chs = after_bang.chars();
            if chs.next().is_none() {
                return false;
            }
            s = chs.as_str();
            continue;
        }
        let mut chs = s.chars();
        let Some(ch) = chs.next() else {
            break;
        };
        if matches!(
            ch,
            'C' | 'c'
                | 'Y'
                | 'y'
                | 'M'
                | 'm'
                | 'N'
                | 'n'
                | 'D'
                | 'd'
                | 'W'
                | 'w'
                | 'J'
                | 'j'
                | 'L'
                | 'l'
                | 'q'
                | 'h'
                | '.'
                | ','
                | ':'
                | '-'
                | '/'
                | '_'
                | '\''
        ) {
            s = chs.as_str();
        } else {
            return false;
        }
    }
    true
}

/// Validate the mask suffix of a Stata datetime display format (`%t[cCdwmqhy]<mask>` or
/// `%tb<cal>:<mask>`) using Stata's exact disjoint modern/legacy grammars.
fn is_valid_stata_datetime_mask(mask: &str) -> bool {
    if mask.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    is_modern_stata_datetime_mask(mask) || is_legacy_stata_datetime_mask(mask)
}

fn is_valid_stata_fmt_syntax(f_trim: &str) -> bool {
    // Plain numeric width/decimal shorthand (e.g. `b(1)`, `se(3)`) is accepted by Stata `estimates table`.
    if f_trim.parse::<f64>().is_ok_and(f64::is_finite) {
        return true;
    }
    let Some(body) = f_trim.strip_prefix('%') else {
        return false;
    };
    if matches!(f_trim, "%21x" | "%-21x") {
        return true;
    }
    if is_stata_string_fmt(f_trim) {
        return true;
    }
    // Date/time formats: `%[-]?t[cCdwmqhyg]...` and business calendar `%tb<name>[:<mask>]`
    // (Stata rejects leading `-` on `%tb` business calendar formats).
    // Checked before `format_display` because `format_display` accepts arbitrary `%t...` suffixes.
    let (has_minus, t_body) = match body.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    if let Some(after_t) = t_body.strip_prefix('t') {
        let mut chars = after_t.chars();
        let Some(kind) = chars.next() else {
            return false;
        };
        let rest = chars.as_str();
        if kind == 'b' {
            if has_minus {
                return false;
            }
            let (cal, mask_opt) = match rest.split_once(':') {
                Some((c, m)) => (c, Some(m)),
                None => (rest, None),
            };
            let valid_cal = !cal.is_empty()
                && cal
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && cal.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            return valid_cal && mask_opt.is_none_or(is_valid_stata_datetime_mask);
        }
        if kind == 'g' {
            return rest.is_empty();
        }
        if matches!(kind, 'c' | 'C' | 'd' | 'w' | 'm' | 'q' | 'h' | 'y') {
            return is_valid_stata_datetime_mask(rest);
        }
        return false;
    }
    crate::runtime::expr_ext::format_display(crate::dataset::StataNum::Finite(0.0), f_trim)
        .is_some()
}

fn validate_est_table_fmt(fmt: Option<&str>) -> Result<(), SessionError> {
    if let Some(f) = fmt {
        let f_trim = f.trim();
        if !is_valid_stata_fmt_syntax(f_trim) {
            return Err(SessionError::runtime(
                120,
                format!("invalid %fmt '{f_trim}'"),
            ));
        }
    }
    Ok(())
}

fn exec_estimates_table_inner(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let mut show: Vec<(TableStat, Option<String>)> = Vec::new();
    let mut b_fmt: Option<String> = None;
    let mut stats: Vec<String> = Vec::new();
    let mut star: Option<[f64; 3]> = None;
    let mut keep: Vec<String> = Vec::new();
    let mut drop: Vec<String> = Vec::new();
    let mut title: Option<String> = None;
    let mut eform = false;
    let mut varwidth: usize = 12;
    let mut modelwidth: usize = 12;
    let mut show_baselevels = false;
    let mut show_omitted = true;
    let mut use_fvlabel = true;
    let mut vsquish = false;
    for opt in opts {
        let lower = opt.name.to_ascii_lowercase();
        let arg = opt.arg.as_deref().map(str::trim);
        let fmt = || {
            arg.filter(|a| !a.is_empty())
                .map(|a| crate::runtime::macros::unquote_stata_literal(a).to_string())
        };
        match lower.as_str() {
            "b" => {
                let f = fmt();
                if let Err(e) = validate_est_table_fmt(f.as_deref()) {
                    session.r_returns_mut().clear();
                    return Err(e);
                }
                b_fmt = f;
            }
            "se" => {
                let f = fmt();
                if let Err(e) = validate_est_table_fmt(f.as_deref()) {
                    session.r_returns_mut().clear();
                    return Err(e);
                }
                show.push((TableStat::Se, f));
            }
            "t" => {
                let f = fmt();
                if let Err(e) = validate_est_table_fmt(f.as_deref()) {
                    session.r_returns_mut().clear();
                    return Err(e);
                }
                show.push((TableStat::T, f));
            }
            "p" => {
                let f = fmt();
                if let Err(e) = validate_est_table_fmt(f.as_deref()) {
                    session.r_returns_mut().clear();
                    return Err(e);
                }
                show.push((TableStat::P, f));
            }
            "stats" | "stat" | "stats_" => {
                stats.extend(
                    arg.unwrap_or_default()
                        .split_whitespace()
                        .map(str::to_string),
                );
            }
            "star" => {
                let levels = match arg.filter(|a| !a.is_empty()) {
                    None => [0.05, 0.01, 0.001],
                    Some(a) => {
                        let parsed: Vec<f64> = a
                            .split_whitespace()
                            .map(|t| t.parse::<f64>())
                            .collect::<Result<_, _>>()
                            .map_err(|_| SessionError::syntax("star() invalid"))?;
                        let [x, y, z] = parsed.as_slice() else {
                            return Err(SessionError::syntax("star() requires three levels"));
                        };
                        [*x, *y, *z]
                    }
                };
                star = Some(levels);
            }
            "keep" => keep.extend(crate::commands::split_quoted_tokens(
                arg.unwrap_or_default(),
            )?),
            "drop" => drop.extend(crate::commands::split_quoted_tokens(
                arg.unwrap_or_default(),
            )?),
            "title" => {
                title = Some(
                    crate::runtime::macros::unquote_stata_literal(arg.unwrap_or_default())
                        .to_string(),
                );
            }
            "varwidth" | "modelwidth" => {
                let width: usize = arg
                    .unwrap_or_default()
                    .parse()
                    .map_err(|_| SessionError::syntax(format!("{lower}() invalid")))?;
                if lower == "varwidth" {
                    varwidth = width.max(6);
                } else {
                    modelwidth = width.max(6);
                }
            }
            "eform" => {
                opt.no_arg()?;
                eform = true;
            }
            "baselevels" | "allbaselevels" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::option_not_allowed(&opt.name));
                }
                show_baselevels = true;
            }
            "nobaselevels" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option nobaselevels not allowed"));
                }
                show_baselevels = false;
            }
            "noomitted" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option noomitted not allowed"));
                }
                show_omitted = false;
            }
            "omitted" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option omitted not allowed"));
                }
                show_omitted = true;
            }
            "fvlabel" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option fvlabel not allowed"));
                }
                use_fvlabel = true;
            }
            "nofvlabel" => {
                if opt.arg.is_some() {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option nofvlabel not allowed"));
                }
                use_fvlabel = false;
            }
            "vsquish" => {
                if opt.arg.is_some() || vsquish {
                    session.r_returns_mut().clear();
                    return Err(SessionError::syntax("option vsquish not allowed"));
                }
                vsquish = true;
            }
            "equations" | "eq" | "equation" | "newpanel" | "style" | "varlabel"
            | "noemptycells" | "emptycells" | "coded" => {}
            _ => {
                session.r_returns_mut().clear();
                return Err(SessionError::option_not_allowed(&opt.name));
            }
        }
    }
    if star.is_some() && !show.is_empty() {
        session.r_returns_mut().clear();
        return Err(SessionError::syntax(
            "option star not allowed with se, t, or p",
        ));
    }
    let models = table_models(session, args)?;
    let multi = models.len() > 1;

    // Black-box Stata 19.5: a model puts the coefficients that the models before it lack at the end
    // of their equation, and then `_cons` last. A new equation goes to the end as it is. A variable,
    // also with a time-series operator, goes after the last term that ends with it and an operator:
    // `L.x z` and `L2.x x` make `L.x L2.x x z`.
    let mut rows: Vec<((String, String), String)> = Vec::new();
    for m in &models {
        let known: HashSet<String> = rows.iter().map(|((eq, _), _)| eq.clone()).collect();
        for (eq, term) in &m.stripes {
            let ident = term_identity(eq, term);
            if !rows.iter().any(|(id, _)| *id == ident) {
                let last = |suffix: &str| {
                    rows.iter()
                        .rposition(|((other, term), _)| other == eq && term.ends_with(suffix))
                };
                let (op, var) = ident.1.rsplit_once('.').unwrap_or(("", &ident.1));
                let is_variable = !ident.1.contains(['#', '@'])
                    && (op.is_empty() || op.starts_with(|c: char| c.is_ascii_uppercase()));
                let related = (known.contains(eq) && is_variable).then(|| last(&format!(".{var}")));
                let at = related.flatten().or_else(|| last(""));
                let at = at.map_or(rows.len(), |last| last + 1);
                rows.insert(at, (ident, term.clone()));
            }
        }
        for eq in m.stripes.iter().map(|(eq, _)| eq) {
            let is_cons =
                |((other, term), _): &((String, String), String)| other == eq && term == "_cons";
            if known.contains(eq)
                && let Some(cons) = rows.iter().position(is_cons)
                && let Some(last) = rows.iter().rposition(|((other, _), _)| other == eq)
            {
                rows[cons..=last].rotate_left(1);
            }
        }
    }
    if multi {
        for ((_, term), name) in &mut rows {
            name.clone_from(term);
        }
    }
    let expand = |patterns: &[String]| patterns.iter().flat_map(|p| levels_of(p, &rows)).collect();
    let (keep, drop): (Vec<String>, Vec<String>) = (expand(&keep), expand(&drop));
    // Black-box Stata 19.5: an unqualified `keep(pat)` (no `:`) resolves to the first equation in
    // the merged table that contains at least one matching coefficient (e.g. `heckman` `keep(w)`
    // -> `d:w`, `keep(x w)` -> `y:x d:w`, `estimates table r1 hk, keep(x w)` -> `x d:w`, `mlogit`
    // `keep(i.h)` -> `low:0b.h low:1o.h`), whereas `drop(pat)` matches across all equations.
    let keep_targets: Vec<(&str, Option<String>)> = keep
        .iter()
        .map(|pat| {
            if pat.contains(':') {
                (pat.as_str(), None)
            } else {
                let first_match_eq = rows
                    .iter()
                    .find(|((eq, _), display)| coef_pattern_matches(pat, eq, display))
                    .map(|((eq, _), _)| eq.clone());
                (pat.as_str(), first_match_eq)
            }
        })
        .collect();
    for (pat, target_eq) in &keep_targets {
        if !rows.iter().any(|((eq, _), display)| {
            target_eq.as_deref().is_none_or(|te| eq == te) && coef_pattern_matches(pat, eq, display)
        }) {
            session.r_returns_mut().clear();
            return Err(SessionError::syntax(format!("coefficient {pat} not found")));
        }
    }
    for pat in &drop {
        if !rows
            .iter()
            .any(|((eq, _), display)| coef_pattern_matches(pat, eq, display))
        {
            session.r_returns_mut().clear();
            return Err(SessionError::syntax(format!("coefficient {pat} not found")));
        }
    }
    if !keep_targets.is_empty() {
        // Black-box Stata 19.5: in the order of `keep()`, `x z x` for `keep(x z x)`.
        let matches = |(pat, target_eq): &(&str, Option<String>)| {
            let kept = rows.iter().filter(|((eq, _), display)| {
                target_eq.as_deref().is_none_or(|te| eq == te)
                    && coef_pattern_matches(pat, eq, display)
            });
            kept.cloned().collect::<Vec<_>>()
        };
        rows = keep_targets.iter().flat_map(matches).collect();
    }
    if !drop.is_empty() {
        rows.retain(|((eq, _), display)| {
            !drop.iter().any(|p| coef_pattern_matches(p, eq, display))
        });
    }
    if multi || !keep.is_empty() || !drop.is_empty() {
        mark_first_levels(&mut rows);
    }

    // r(coef): k x 2m (b, var), `.z` where a model lacks the coefficient.
    let k = rows.len();
    let m_count = models.len();
    let mut coef_cells = Vec::with_capacity(k * 2 * m_count);
    let mut per_model: Vec<Vec<Result<(f64, f64), StataMissing>>> =
        vec![Vec::with_capacity(k); m_count];
    for (ident, _) in &rows {
        for (cells, m) in per_model.iter_mut().zip(&models) {
            let mut names = m.stripes.iter();
            let found = names.position(|(e, t)| term_identity(e, t) == *ident);
            let cell = match found.map(|j| (j, m.status(j))) {
                None => Err(StataMissing::Z),
                Some((_, Some(status))) => Err(status),
                Some((j, None)) => Ok((m.b[j], m.var[j])),
            };
            coef_cells.extend(match cell {
                Ok((b, var)) => [f64_cell(b), f64_cell(var)],
                Err(status) => [status; 2].map(MatrixCell::Missing),
            });
            cells.push(cell);
        }
    }
    let row_stripes: Vec<(String, String)> = rows
        .iter()
        .map(|((eq, _), display)| (eq.clone(), display.clone()))
        .collect();
    let col_stripes: Vec<(String, String)> = models
        .iter()
        .flat_map(|m| {
            [
                (m.name.clone(), "b".to_string()),
                (m.name.clone(), "var".to_string()),
            ]
        })
        .collect();
    let coef = crate::session::StataMatrix::new(
        k,
        2 * m_count,
        row_stripes.clone(),
        col_stripes,
        coef_cells,
    );

    let stats_matrix = (!stats.is_empty()).then(|| {
        let mut cells = Vec::with_capacity(stats.len() * m_count);
        for s in &stats {
            for m in &models {
                cells.push(match table_stat_value(&m.store, s) {
                    Some(v) => f64_cell(v),
                    None => MatrixCell::Missing(StataMissing::Z),
                });
            }
        }
        crate::session::StataMatrix::new(
            stats.len(),
            m_count,
            stats.iter().map(|s| (String::new(), s.clone())).collect(),
            models
                .iter()
                .map(|m| (String::new(), m.name.clone()))
                .collect(),
            cells,
        )
    });

    // Display.
    let df_r: Vec<Option<f64>> = models
        .iter()
        .map(|m| match m.store.get_scalar("df_r") {
            Some(StataScalar::Float(v)) if v.is_finite() => Some(*v),
            _ => None,
        })
        .collect();
    let width = varwidth + 2 + m_count * (modelwidth + 1);
    let rule = "-".repeat(width);
    let mut lines = Vec::new();
    if let Some(t) = &title {
        lines.push(t.clone());
    }
    lines.push(rule.clone());
    let mut header = format!("{:>varwidth$} |", "Variable");
    for m in &models {
        header.push_str(&format!(
            " {:^modelwidth$}",
            truncate_name(&m.name, modelwidth)
        ));
    }
    lines.push(header);
    lines.push(format!(
        "{}+{}",
        "-".repeat(varwidth + 1),
        "-".repeat(width - varwidth - 2)
    ));
    let mut last_eq: Option<&str> = None;
    for (ri, ((eq, _), display)) in rows.iter().enumerate() {
        if !eq.is_empty() && last_eq != Some(eq.as_str()) {
            lines.push(format!("{:<varwidth$} |", truncate_name(eq, varwidth)));
            last_eq = Some(eq.as_str());
        }
        let mut line = format!("{:>varwidth$} |", truncate_name(display, varwidth));
        for (mi, cells) in per_model.iter().enumerate() {
            let text = match cells[ri] {
                Err(status) => status_text(status).to_string(),
                Ok((b, var)) => {
                    let b_disp = if eform { b.exp() } else { b };
                    let mut t = fmt_table_number(b_disp, b_fmt.as_deref());
                    if let Some(levels) = star {
                        let p = coef_p(b, var, df_r[mi]);
                        let stars = if p < levels[2] {
                            "***"
                        } else if p < levels[1] {
                            "**"
                        } else if p < levels[0] {
                            "*"
                        } else {
                            ""
                        };
                        t.push_str(stars);
                    }
                    t
                }
            };
            line.push_str(&format!(" {text:>modelwidth$}"));
        }
        lines.push(line);
        for (stat, fmt) in &show {
            let mut sub = format!("{:>varwidth$} |", "");
            for (mi, cells) in per_model.iter().enumerate() {
                let text = match cells[ri] {
                    Ok((b, var)) => {
                        let se = var.sqrt();
                        let v = match stat {
                            TableStat::Se => {
                                if eform {
                                    b.exp() * se
                                } else {
                                    se
                                }
                            }
                            TableStat::T => b / se,
                            TableStat::P => coef_p(b, var, df_r[mi]),
                        };
                        fmt_table_number(v, fmt.as_deref())
                    }
                    _ => String::new(),
                };
                sub.push_str(&format!(" {text:>modelwidth$}"));
            }
            lines.push(sub);
        }
    }
    if let Some(sm) = &stats_matrix {
        lines.push(format!(
            "{}+{}",
            "-".repeat(varwidth + 1),
            "-".repeat(width - varwidth - 2)
        ));
        for (si, s) in stats.iter().enumerate() {
            let mut line = format!("{:>varwidth$} |", truncate_name(s, varwidth));
            for mi in 0..m_count {
                let text = match &sm.values[si * m_count + mi] {
                    MatrixCell::Finite(v) => fmt_table_number(*v, None),
                    MatrixCell::Missing(_) => String::new(),
                };
                line.push_str(&format!(" {text:>modelwidth$}"));
            }
            lines.push(line);
        }
    }
    lines.push(rule);
    if let Some(levels) = star {
        lines.push(format!(
            "{:>width$}",
            format!(
                "Legend: * p<{}; ** p<{}; *** p<{}",
                fmt_level(levels[0]),
                fmt_level(levels[1]),
                fmt_level(levels[2])
            )
        ));
    } else if !show.is_empty() {
        let mut legend = vec!["b"];
        for (stat, _) in &show {
            legend.push(match stat {
                TableStat::Se => "se",
                TableStat::T => "t",
                TableStat::P => "p",
            });
        }
        lines.push(format!(
            "{:>width$}",
            format!("Legend: {}", legend.join("/"))
        ));
    }
    session.write_output_line("");
    for line in lines {
        session.write_output_line(&line);
    }

    let fmt_docx_num = |v: f64, fmt: Option<&str>| -> String {
        if !v.is_finite() {
            return ".".to_string();
        }
        let spec = fmt.unwrap_or("%10.0g");
        if matches!(spec, "%21x" | "%-21x") {
            return crate::session::format_stata_hex21(v);
        }
        crate::runtime::expr_ext::format_display(crate::dataset::StataNum::Finite(v), spec)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| fmt_table_number(v, fmt))
    };
    let mut docx_rows: Vec<Vec<String>> = Vec::new();
    let mut docx_hdr = Vec::with_capacity(m_count + 1);
    docx_hdr.push("Variable".to_string());
    for m in &models {
        let mut h = m.name.clone();
        if star.is_some() {
            h.push_str("\u{2000}\u{2000}\u{2000}");
        }
        docx_hdr.push(h);
    }
    docx_rows.push(docx_hdr);
    let distinct_eqs: std::collections::BTreeSet<&str> =
        rows.iter().map(|((eq, _), _)| eq.as_str()).collect();
    let show_eq_headers = distinct_eqs.len() > 1;
    // Collect factor variable names present in the active `e()` stripes (Stata only resolves
    // factor value labels in `estimates table` etables for factor variables present in active `e()`).
    let mut active_fv_vars: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Some(active) = session.active_estimation() {
        for (_, term) in &active.stripes {
            for atom in term.split('#') {
                if let Some((op, var)) = atom.split_once('.')
                    && !var.is_empty()
                    && op
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '-')
                {
                    active_fv_vars.insert(var.to_string());
                }
            }
        }
    }
    // Whether every model that has the coefficient has the same reason for no estimate.
    let is_all = |ri: usize, status: StataMissing| {
        let mut cells = per_model.iter().map(|cells| cells[ri]);
        cells.all(|cell| cell == Err(status) || cell == Err(StataMissing::Z))
    };
    // Pre-compute visible (non-skipped) level counts and value-label resolution per `(eq, grp)`.
    // Black-box Stata 19.5:
    // - A factor prints inline (`1.kk`, `2.g`) only when `!show_baselevels`, exactly 1 visible
    //   level exists in the group, AND no value label resolved for that group.
    // - Skipping a hidden base level (`all_base_row && !show_baselevels`) resets the active
    //   factor group so a subsequent visible level re-opens the group header after a blank row
    //   (e.g. `ib2.g` -> `g / low / '' / g / high`, `i.g##i.h` -> `g#h / mid#Yes / '' / g#h / high#Yes`).
    // - A trailing blank row separates a grouped factor from a following plain term (`_cons`, `x`)
    //   when `!vsquish` and either the group had >= 2 visible levels total or `m_count > 1`.
    let mut fv_group_visible_count: std::collections::BTreeMap<(String, String), usize> =
        std::collections::BTreeMap::new();
    let mut fv_group_has_label: std::collections::BTreeMap<(String, String), bool> =
        std::collections::BTreeMap::new();
    for (ri, ((eq, _), display)) in rows.iter().enumerate() {
        if eq == "/" {
            continue;
        }
        let all_base_row = is_all(ri, StataMissing::B);
        if all_base_row && !show_baselevels {
            continue;
        }
        if let Some((grp, _, has_vl)) =
            parse_fv_group_and_label(session.dataset(), display, use_fvlabel, &active_fv_vars)
        {
            let key = (eq.clone(), grp);
            *fv_group_visible_count.entry(key.clone()).or_insert(0) += 1;
            if has_vl {
                fv_group_has_label.insert(key, true);
            }
        }
    }
    let empty_row = || vec![String::new(); m_count + 1];
    let mut last_docx_eq: Option<&str> = None;
    let mut active_fv_var: Option<String> = None;
    let mut pending_fv_trailing_blank = false;
    let mut skipped_base_before_next = false;
    let mut eq_has_emitted_row = false;
    for (ri, ((eq, _), display)) in rows.iter().enumerate() {
        let is_slash_eq = eq == "/";
        if show_eq_headers && !is_slash_eq && last_docx_eq != Some(eq.as_str()) {
            active_fv_var = None;
            pending_fv_trailing_blank = false;
            skipped_base_before_next = false;
            let mut eq_row = empty_row();
            eq_row[0] = if eq.is_empty() {
                "_".to_string()
            } else {
                eq.clone()
            };
            docx_rows.push(eq_row);
            last_docx_eq = Some(eq.as_str());
            eq_has_emitted_row = false;
        } else if is_slash_eq && last_docx_eq != Some("/") {
            active_fv_var = None;
            pending_fv_trailing_blank = false;
            skipped_base_before_next = false;
            last_docx_eq = Some("/");
        }

        let all_base_row = is_all(ri, StataMissing::B);
        let fv_parsed = if is_slash_eq {
            None
        } else {
            parse_fv_group_and_label(session.dataset(), display, use_fvlabel, &active_fv_vars)
        };
        if fv_parsed.is_some() && all_base_row && !show_baselevels {
            if let Some(prev_fv) = active_fv_var.take() {
                let prev_vis = fv_group_visible_count
                    .get(&(eq.clone(), prev_fv))
                    .copied()
                    .unwrap_or(0);
                if prev_vis >= 2 || m_count > 1 {
                    pending_fv_trailing_blank = true;
                }
            }
            skipped_base_before_next = true;
            continue;
        }
        let keep_inline = fv_parsed.as_ref().is_some_and(|(grp, _, _)| {
            let key = (eq.clone(), grp.clone());
            let vis = fv_group_visible_count.get(&key).copied().unwrap_or(0);
            let has_lbl = fv_group_has_label.get(&key).copied().unwrap_or(false);
            m_count == 1 && !show_baselevels && vis == 1 && !has_lbl
        });
        if let Some((fv_var, fv_lvl, _)) = fv_parsed.filter(|_| !keep_inline) {
            if active_fv_var.as_deref() != Some(fv_var.as_str()) {
                if !vsquish
                    && eq_has_emitted_row
                    && docx_rows
                        .last()
                        .is_some_and(|r| !r.iter().all(String::is_empty))
                {
                    docx_rows.push(empty_row());
                }
                let mut hdr_row = empty_row();
                hdr_row[0] = fv_var.clone();
                docx_rows.push(hdr_row);
                active_fv_var = Some(fv_var);
            }
            pending_fv_trailing_blank = false;
            skipped_base_before_next = false;
            let mut drow = Vec::with_capacity(m_count + 1);
            drow.push(fv_lvl);
            for (mi, cells) in per_model.iter().enumerate() {
                let cell_txt = match cells[ri] {
                    Ok((b, var)) => {
                        let b_disp = if eform { b.exp() } else { b };
                        let mut t = fmt_docx_num(b_disp, b_fmt.as_deref());
                        if let Some(levels) = star {
                            let p = coef_p(b, var, df_r[mi]);
                            let suffix = if p < levels[2] {
                                "***"
                            } else if p < levels[1] {
                                "**\u{2000}"
                            } else if p < levels[0] {
                                "*\u{2000}\u{2000}"
                            } else {
                                "\u{2000}\u{2000}\u{2000}"
                            };
                            t.push_str(suffix);
                        }
                        t
                    }
                    Err(status) if status != StataMissing::Z => status_text(status).to_string(),
                    Err(_) => {
                        if star.is_some() {
                            "\u{2000}\u{2000}\u{2000}".to_string()
                        } else {
                            String::new()
                        }
                    }
                };
                drow.push(cell_txt);
            }
            docx_rows.push(drow);
            eq_has_emitted_row = true;
        } else {
            let need_fv_trailing = if let Some(prev_fv) = active_fv_var.take() {
                let prev_vis = fv_group_visible_count
                    .get(&(eq.clone(), prev_fv))
                    .copied()
                    .unwrap_or(0);
                prev_vis >= 2 || m_count > 1
            } else {
                pending_fv_trailing_blank
            };
            pending_fv_trailing_blank = false;
            if (need_fv_trailing || (keep_inline && skipped_base_before_next && eq_has_emitted_row))
                && !vsquish
                && !is_slash_eq
                && docx_rows
                    .last()
                    .is_some_and(|r| !r.iter().all(String::is_empty))
            {
                docx_rows.push(empty_row());
            }
            skipped_base_before_next = false;
            if is_all(ri, StataMissing::O) && !show_omitted {
                continue;
            }
            let row_label = if is_slash_eq {
                format!("/{display}")
            } else if let Some(stripped) = display.strip_prefix("o.") {
                stripped.to_string()
            } else {
                display.clone()
            };
            let mut drow = Vec::with_capacity(m_count + 1);
            drow.push(row_label);
            for (mi, cells) in per_model.iter().enumerate() {
                let cell_txt = match cells[ri] {
                    Ok((b, var)) => {
                        let b_disp = if eform && !is_slash_eq { b.exp() } else { b };
                        let mut t = fmt_docx_num(b_disp, b_fmt.as_deref());
                        if let Some(levels) = star {
                            let p = coef_p(b, var, df_r[mi]);
                            let suffix = if p < levels[2] {
                                "***"
                            } else if p < levels[1] {
                                "**\u{2000}"
                            } else if p < levels[0] {
                                "*\u{2000}\u{2000}"
                            } else {
                                "\u{2000}\u{2000}\u{2000}"
                            };
                            t.push_str(suffix);
                        }
                        t
                    }
                    Err(status) if status != StataMissing::Z => status_text(status).to_string(),
                    Err(_) => {
                        if star.is_some() {
                            "\u{2000}\u{2000}\u{2000}".to_string()
                        } else {
                            String::new()
                        }
                    }
                };
                drow.push(cell_txt);
            }
            docx_rows.push(drow);
            eq_has_emitted_row = true;
        }
        for (stat, fmt) in &show {
            let mut srow = Vec::with_capacity(m_count + 1);
            srow.push(String::new());
            for (mi, cells) in per_model.iter().enumerate() {
                let txt = match cells[ri] {
                    Ok((b, var)) => {
                        if !var.is_finite() || var <= 0.0 {
                            String::new()
                        } else {
                            let se = var.sqrt();
                            let v = match stat {
                                TableStat::Se => {
                                    if eform && !is_slash_eq {
                                        b.exp() * se
                                    } else {
                                        se
                                    }
                                }
                                TableStat::T => b / se,
                                TableStat::P => coef_p(b, var, df_r[mi]),
                            };
                            fmt_docx_num(v, fmt.as_deref())
                        }
                    }
                    _ => String::new(),
                };
                srow.push(txt);
            }
            docx_rows.push(srow);
        }
    }
    if let Some(sm) = &stats_matrix {
        for (si, s) in stats.iter().enumerate() {
            let mut srow = Vec::with_capacity(m_count + 1);
            srow.push(s.clone());
            for mi in 0..m_count {
                let mut txt = match &sm.values[si * m_count + mi] {
                    MatrixCell::Finite(v) => fmt_docx_num(*v, None),
                    MatrixCell::Missing(_) => String::new(),
                };
                if star.is_some() {
                    txt.push_str("\u{2000}\u{2000}\u{2000}");
                }
                srow.push(txt);
            }
            docx_rows.push(srow);
        }
    }

    let r = session.r_returns_mut();
    r.clear();
    r.set_macro(
        "names",
        models
            .iter()
            .map(TableModel::listed_name)
            .collect::<Vec<_>>()
            .join(" "),
    );
    r.set_matrix("coef", coef);
    if let Some(sm) = stats_matrix {
        r.set_matrix("stats", sm);
    }
    let has_string_fmt = b_fmt.as_deref().is_some_and(is_stata_string_fmt)
        || show
            .iter()
            .any(|(_, f)| f.as_deref().is_some_and(is_stata_string_fmt));
    session.set_displayed_etable(Some(crate::session::DisplayedEtable::EstimatesTable {
        rows: if has_string_fmt {
            Vec::new()
        } else {
            docx_rows
        },
        shown: true,
    }));
    Ok(())
}

fn f64_cell(v: f64) -> MatrixCell {
    if v.is_finite() {
        MatrixCell::Finite(v)
    } else {
        MatrixCell::Missing(StataMissing::Dot)
    }
}

fn table_stat_value(store: &crate::session::ReturnStore, name: &str) -> Option<f64> {
    let get = |n: &str| match store.get_scalar(n) {
        Some(StataScalar::Float(v)) => Some(*v),
        _ => None,
    };
    match name {
        "aic" | "bic" => {
            let ll = get("ll")?;
            let n = get("N")?;
            let k = get("rank").or_else(|| get("df_m").map(|d| d + 1.0))?;
            Some(if name == "aic" {
                -2.0 * ll + 2.0 * k
            } else {
                -2.0 * ll + n.ln() * k
            })
        }
        _ => get(name),
    }
}

fn coef_p(b: f64, var: f64, df_r: Option<f64>) -> f64 {
    use statrs::distribution::{ContinuousCDF, Normal, StudentsT};
    let t = (b / var.sqrt()).abs();
    if !t.is_finite() {
        return f64::NAN;
    }
    match df_r {
        Some(df) if df > 0.0 => StudentsT::new(0.0, 1.0, df).map_or(f64::NAN, |d| 2.0 * d.sf(t)),
        _ => Normal::new(0.0, 1.0).map_or(f64::NAN, |d| 2.0 * d.sf(t)),
    }
}

fn fmt_level(v: f64) -> String {
    let s = format!("{v}");
    s.strip_prefix('0').map_or(s.clone(), str::to_string)
}

fn truncate_name(name: &str, width: usize) -> String {
    if name.chars().count() <= width {
        name.to_string()
    } else {
        let head: String = name.chars().take(width.saturating_sub(3)).collect();
        let tail: String = name
            .chars()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{head}~{tail}")
    }
}

fn fmt_table_number(v: f64, fmt: Option<&str>) -> String {
    if !v.is_finite() {
        return ".".to_string();
    }
    if let Some(f) = fmt
        && let Some(spec) = f.strip_prefix('%')
        && let Some(body) = spec.strip_suffix('f')
        && let Some((_, dec)) = body.split_once('.')
        && let Ok(d) = dec.parse::<usize>()
    {
        return format!("{v:.d$}");
    }
    crate::session::format_stata_number(v)
}

/// Execute `estimates stats [namelist] [, n(#) all]`: posts `r(S)` (`m x 6`: `N ll0 ll df AIC BIC`).
fn exec_estimates_stats(
    session: &mut StataSession,
    args: &[&str],
    opts: &[crate::commands::ParsedOption],
) -> Result<(), SessionError> {
    let mut n_override: Option<f64> = None;
    for opt in opts {
        let l = opt.name.to_ascii_lowercase();
        if l == "n" && opt.arg.is_some() {
            let raw = opt.arg.as_deref().unwrap_or("").trim();
            n_override = Some(
                raw.parse::<f64>()
                    .map_err(|_| SessionError::syntax(format!("n({raw}) invalid")))?,
            );
        } else if l == "all" {
            return Err(SessionError::not_implemented("estimates stats, all"));
        } else {
            return Err(SessionError::syntax(format!(
                "option {} not allowed on estimates stats",
                opt.name
            )));
        }
    }
    let names: Vec<String> = if args.is_empty() {
        vec![".".to_string()]
    } else if args.len() == 1 && (args[0] == "*" || args[0] == "_all") {
        let stored = session.stored_estimate_names();
        if stored.is_empty() {
            return Err(SessionError::runtime(301, "last estimates not found"));
        }
        stored.iter().map(|s| (*s).to_string()).collect()
    } else {
        args.iter().map(|s| (*s).to_string()).collect()
    };

    let get_scalar = |store: &crate::session::ReturnStore, k: &str| -> Option<f64> {
        match store.get_scalar(k) {
            Some(StataScalar::Float(v)) if v.is_finite() => Some(*v),
            _ => None,
        }
    };
    let mut row_stripes = Vec::with_capacity(names.len());
    let mut values = Vec::with_capacity(names.len() * 6);
    let mut shown: Vec<(String, [f64; 6])> = Vec::with_capacity(names.len());
    for name in &names {
        let store = if name == "." {
            if session.e_returns().get_macro("cmd").is_none() {
                return Err(SessionError::runtime(301, "last estimates not found"));
            }
            session.e_returns()
        } else {
            &session
                .stored_estimates()
                .get(name)
                .ok_or_else(|| {
                    SessionError::runtime(111, format!("estimation result {name} not found"))
                })?
                .e_returns
        };
        let n = n_override
            .or_else(|| get_scalar(store, "N"))
            .unwrap_or(f64::NAN);
        let ll0 = get_scalar(store, "ll_0").unwrap_or(f64::NAN);
        let ll = get_scalar(store, "ll").unwrap_or(f64::NAN);
        let df = get_scalar(store, "rank")
            .or_else(|| get_scalar(store, "df_m").map(|d| d + 1.0))
            .unwrap_or(f64::NAN);
        let aic = if ll.is_finite() && df.is_finite() {
            -2.0 * ll + 2.0 * df
        } else {
            f64::NAN
        };
        let bic = if ll.is_finite() && df.is_finite() && n.is_finite() && n > 0.0 {
            -2.0 * ll + n.ln() * df
        } else {
            f64::NAN
        };
        row_stripes.push((String::new(), name.clone()));
        let active = store.get_macro("_estimates_name").filter(|_| name == ".");
        shown.push((
            active.unwrap_or(name).to_string(),
            [n, ll0, ll, df, aic, bic],
        ));
        for v in [n, ll0, ll, df, aic, bic] {
            values.push(if v.is_finite() {
                MatrixCell::Finite(v)
            } else {
                MatrixCell::Missing(StataMissing::Dot)
            });
        }
    }
    let col_stripes: Vec<(String, String)> = ["N", "ll0", "ll", "df", "AIC", "BIC"]
        .iter()
        .map(|c| (String::new(), (*c).to_string()))
        .collect();
    let mat = crate::session::StataMatrix::new(names.len(), 6, row_stripes, col_stripes, values);
    session.r_returns_mut().clear();
    session.r_returns_mut().set_matrix("S", mat);
    session.write_output_line(&information_criteria(&shown, n_override.is_some()));
    Ok(())
}

/// Execute `lrtest modelspec1 [modelspec2] [, stats dir force df(#)]`.
pub fn exec_lrtest(session: &mut StataSession, rest: &str) -> Result<(), SessionError> {
    session.clear_displayed_etable();
    let (main, opts_raw) = split_options(rest);
    let mut df_override: Option<f64> = None;
    let mut force = false;
    for opt in parse_options(opts_raw)? {
        let l = opt.name.to_ascii_lowercase();
        match l.as_str() {
            "df" => {
                let raw = opt.arg.as_deref().unwrap_or("").trim();
                df_override = Some(
                    raw.parse::<f64>()
                        .map_err(|_| SessionError::syntax(format!("df({raw}) invalid")))?,
                );
            }
            "force" | "stats" | "dir" | "composite" => {
                if l == "force" {
                    force = true;
                }
            }
            _ => {
                return Err(SessionError::syntax(format!(
                    "option {} not allowed on lrtest",
                    opt.name
                )));
            }
        }
    }
    let toks: Vec<&str> = main.split_whitespace().collect();
    let (m1, m2) = match toks.as_slice() {
        [a] => (*a, "."),
        [a, b] => (*a, *b),
        _ => {
            return Err(SessionError::syntax(
                "lrtest expects one or two model names",
            ));
        }
    };
    struct LrModel {
        ll: f64,
        df: f64,
        n: f64,
        cmd: String,
        depvar: String,
        vcetype: String,
        prefix: String,
    }
    let fetch = |name: &str| -> Result<LrModel, SessionError> {
        let store = if name == "." {
            if session.e_returns().get_macro("cmd").is_none() {
                return Err(SessionError::runtime(301, "last estimates not found"));
            }
            session.e_returns()
        } else {
            &session
                .stored_estimates()
                .get(name)
                .ok_or_else(|| {
                    SessionError::runtime(111, format!("estimation result {name} not found"))
                })?
                .e_returns
        };
        let get = |k: &str| match store.get_scalar(k) {
            Some(StataScalar::Float(v)) if v.is_finite() => Some(*v),
            _ => None,
        };
        let ll = get("ll").ok_or_else(|| {
            SessionError::runtime(321, format!("e(ll) not found for model {name}"))
        })?;
        let df = get("rank")
            .or_else(|| get("df_m").map(|d| d + 1.0))
            .unwrap_or(0.0);
        let n = get("N").unwrap_or(f64::NAN);
        let cmd = store.get_macro("cmd").unwrap_or("").to_string();
        let depvar = store.get_macro("depvar").unwrap_or("").trim().to_string();
        let vcetype = store
            .get_macro("vcetype")
            .unwrap_or("")
            .to_ascii_lowercase();
        let prefix = store.get_macro("prefix").unwrap_or("").to_ascii_lowercase();
        Ok(LrModel {
            ll,
            df,
            n,
            cmd,
            depvar,
            vcetype,
            prefix,
        })
    };
    let mod1 = fetch(m1)?;
    let mod2 = fetch(m2)?;
    if !force {
        if !mod1.depvar.is_empty() && !mod2.depvar.is_empty() && mod1.depvar != mod2.depvar {
            return Err(SessionError::runtime(
                498,
                format!(
                    "dependent variables differ ({} vs {}); use force to override",
                    mod1.depvar, mod2.depvar
                ),
            ));
        }
        for (nm, m) in [(m1, &mod1), (m2, &mod2)] {
            if m.prefix == "svy"
                || matches!(
                    m.vcetype.as_str(),
                    "robust" | "semirobust" | "bootstrap" | "jackknife" | "linearized"
                )
            {
                return Err(SessionError::runtime(
                    498,
                    format!("lrtest is not valid after {} estimation ({nm})", m.vcetype),
                ));
            }
        }
        if mod1.n.is_finite() && mod2.n.is_finite() && (mod1.n - mod2.n).abs() > 0.5 {
            return Err(SessionError::runtime(
                498,
                format!(
                    "observations differ: {} vs. {}",
                    mod1.n as i64, mod2.n as i64
                ),
            ));
        }
        if !mod1.cmd.is_empty() && !mod2.cmd.is_empty() && mod1.cmd != mod2.cmd {
            return Err(SessionError::runtime(
                498,
                format!(
                    "models were estimated with different commands: {} vs. {}",
                    mod1.cmd, mod2.cmd
                ),
            ));
        }
        if df_override.is_none() && (mod1.df - mod2.df).abs() < 0.5 {
            return Err(SessionError::runtime(
                498,
                "df(unrestricted) = df(restricted) = 0",
            ));
        }
    }
    let (ll_big, df_big, ll_small, df_small) = if mod1.df >= mod2.df {
        (mod1.ll, mod1.df, mod2.ll, mod2.df)
    } else {
        (mod2.ll, mod2.df, mod1.ll, mod1.df)
    };
    let chi2 = 2.0 * (ll_big - ll_small);
    let df = df_override.unwrap_or_else(|| (df_big - df_small).abs());
    let p = if df > 0.0 {
        if chi2 <= 0.0 {
            1.0
        } else {
            crate::estimation::ml_common::chi2_tail(df, chi2)
        }
    } else {
        f64::NAN
    };
    session.r_returns_mut().clear();
    session
        .r_returns_mut()
        .set_scalar("chi2", StataScalar::from_f64(chi2));
    session
        .r_returns_mut()
        .set_scalar("df", StataScalar::from_f64(df));
    session
        .r_returns_mut()
        .set_scalar("p", StataScalar::from_f64(p));
    session.write_output_line(&format!(
        "Likelihood-ratio test: LR chi2({df:.0}) = {chi2:.2}   Prob > chi2 = {p:.4}"
    ));
    Ok(())
}
