use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Difficulty {
    #[default]
    Simple,
    Medium,
    Hard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchTask {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub difficulty: Difficulty,
    pub prompt: String,
    #[serde(alias = "test_cmd")]
    pub verify_cmd: String,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default)]
    pub setup_files: Vec<SetupFile>,
    #[serde(default, alias = "repo")]
    pub repo_path: Option<PathBuf>,
}

fn default_max_steps() -> usize {
    15
}

#[derive(Debug, Deserialize)]
struct TomlTaskFile {
    task: Option<BenchTask>,
    #[serde(default)]
    tasks: Vec<BenchTask>,
}

pub fn load_tasks_from_toml(path: &Path) -> Result<Vec<BenchTask>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read bench tasks {}: {e}", path.display()))?;
    if let Ok(file) = toml::from_str::<TomlTaskFile>(&raw) {
        if let Some(single) = file.task {
            return Ok(vec![single]);
        }
        if !file.tasks.is_empty() {
            return Ok(file.tasks);
        }
    }
    let single = toml::from_str::<BenchTask>(&raw)
        .map_err(|e| format!("invalid bench task TOML {}: {e}", path.display()))?;
    Ok(vec![single])
}

pub fn load_tasks_from_path(path: &Path) -> Result<Vec<BenchTask>, String> {
    if !path.is_dir() {
        return load_tasks_from_toml(path);
    }
    let mut files: Vec<PathBuf> = fs::read_dir(path)
        .map_err(|e| format!("cannot read bench tasks dir {}: {e}", path.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|entry| {
            entry.is_file() && entry.extension().and_then(|e| e.to_str()) == Some("toml")
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no *.toml bench tasks in {}", path.display()));
    }
    let mut tasks = Vec::new();
    for file in files {
        tasks.extend(load_tasks_from_toml(&file)?);
    }
    Ok(tasks)
}

pub fn prepare_sandbox(task: &BenchTask) -> Result<TempDir, std::io::Error> {
    let dir = TempDir::new()?;
    if let Some(repo) = &task.repo_path {
        copy_dir_recursive(repo, dir.path())?;
    }
    for file in &task.setup_files {
        let target = dir.path().join(&file.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, &file.content)?;
    }
    Ok(dir)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_str(), Some(".git" | "target" | ".trine")) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&to)?;
            copy_dir_recursive(&from, &to)?;
        } else if entry.file_type()?.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub fn builtin_tasks() -> Vec<BenchTask> {
    vec![
        BenchTask {
            id: "builtin_1_fix_typo".to_string(),
            title: "Single-file bugfix".to_string(),
            difficulty: Difficulty::Simple,
            prompt: "Fix the bug in src/math.rs so `add_one(x)` returns `x + 1` instead of `x + 2`, then ensure tests pass.".to_string(),
            verify_cmd: "rustc --test src/math.rs -o ./bench_bin && ./bench_bin".to_string(),
            max_steps: 10,
            setup_files: vec![SetupFile {
                path: "src/math.rs".to_string(),
                content: "pub fn add_one(x: i32) -> i32 {\n    x + 2\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_add_one() {\n        assert_eq!(add_one(41), 42);\n    }\n}\n".to_string(),
            }],
            repo_path: None,
        },
        BenchTask {
            id: "builtin_2_refactor_sig".to_string(),
            title: "3-file signature refactor".to_string(),
            difficulty: Difficulty::Medium,
            prompt: "Change `greet(name: &str)` in `src/greeter.rs` to `greet(name: &str, excited: bool)` (appending `!` when `excited` is true, `.` otherwise), and update callers in `src/app.rs` and `src/main.rs`.".to_string(),
            verify_cmd: "rustc --test src/main.rs -o ./bench_bin && ./bench_bin".to_string(),
            max_steps: 14,
            setup_files: vec![
                SetupFile {
                    path: "src/greeter.rs".to_string(),
                    content: "pub fn greet(name: &str) -> String {\n    format!(\"Hello, {name}.\")\n}\n".to_string(),
                },
                SetupFile {
                    path: "src/app.rs".to_string(),
                    content: "use crate::greeter::greet;\n\npub fn welcome(user: &str) -> String {\n    greet(user)\n}\n".to_string(),
                },
                SetupFile {
                    path: "src/main.rs".to_string(),
                    content: "mod greeter;\nmod app;\n\nfn main() {\n    println!(\"{}\", app::welcome(\"world\"));\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn test_greet_variants() {\n        assert_eq!(crate::greeter::greet(\"Ada\", true), \"Hello, Ada!\");\n        assert_eq!(crate::greeter::greet(\"Ada\", false), \"Hello, Ada.\");\n        assert!(!crate::app::welcome(\"Ada\").is_empty());\n    }\n}\n".to_string(),
                },
            ],
            repo_path: None,
        },
        BenchTask {
            id: "builtin_3_fix_from_log".to_string(),
            title: "Fix failure from error log".to_string(),
            difficulty: Difficulty::Medium,
            prompt: "Read `error.log` and fix the division-by-zero panic in `src/ratio.rs` so `percent(0, 0)` returns `0`.".to_string(),
            verify_cmd: "rustc --test src/ratio.rs -o ./bench_bin && ./bench_bin".to_string(),
            max_steps: 12,
            setup_files: vec![
                SetupFile {
                    path: "error.log".to_string(),
                    content: "thread 'tests::test_zero_total' panicked at src/ratio.rs:2:5:\nattempt to divide by zero\n".to_string(),
                },
                SetupFile {
                    path: "src/ratio.rs".to_string(),
                    content: "pub fn percent(part: u64, total: u64) -> u64 {\n    (part * 100) / total\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_zero_total() {\n        assert_eq!(percent(0, 0), 0);\n        assert_eq!(percent(1, 4), 25);\n    }\n}\n".to_string(),
                },
            ],
            repo_path: None,
        },
        BenchTask {
            id: "builtin_4_add_fn_ast".to_string(),
            title: "Add function matching existing AST".to_string(),
            difficulty: Difficulty::Hard,
            prompt: "Inspect `src/stats.rs` and add `pub fn median(values: &[i64]) -> Option<i64>` (returning `None` for empty slices, or the middle element of a sorted copy for odd/even lengths using `values[len / 2]`).".to_string(),
            verify_cmd: "rustc --test src/stats.rs -o ./bench_bin && ./bench_bin".to_string(),
            max_steps: 14,
            setup_files: vec![SetupFile {
                path: "src/stats.rs".to_string(),
                content: "pub fn sum(values: &[i64]) -> i64 {\n    values.iter().sum()\n}\n\npub fn min_value(values: &[i64]) -> Option<i64> {\n    values.iter().copied().min()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_stats() {\n        assert_eq!(sum(&[1, 2, 3]), 6);\n        assert_eq!(min_value(&[3, 1, 2]), Some(1));\n        assert_eq!(median(&[]), None);\n        assert_eq!(median(&[5, 1, 3]), Some(3));\n        assert_eq!(median(&[4, 1, 3, 2]), Some(3));\n    }\n}\n".to_string(),
            }],
            repo_path: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_tasks_from_path_reads_a_directory_in_name_order() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("bench/tasks");
        if !dir.is_dir() {
            return;
        }
        let tasks = load_tasks_from_path(&dir).expect("bench/tasks directory loads");
        assert_eq!(tasks.len(), 5, "expected 5 tasks from the directory");
        let ids: Vec<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "noisy_log_large_files",
                "multifile_refactor",
                "false_trail_bug",
                "hashline_repetitive_code",
                "multi_constraint_algo",
            ],
            "tasks must come back in file-name order"
        );
        let single = load_tasks_from_path(&dir.join("01_noisy_log_large_files.toml"))
            .expect("single task file loads");
        assert_eq!(single.len(), 1);
        assert!(!single[0].verify_cmd.trim().is_empty());
    }

    #[test]
    fn bundled_task_files_load_and_validate() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("bench/tasks");
        if !dir.is_dir() {
            return;
        }
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .expect("bench/tasks directory exists")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 5, "expected 5 bundled benchmark tasks");
        for file in files {
            let tasks = load_tasks_from_toml(&file)
                .unwrap_or_else(|e| panic!("{} did not load: {e}", file.display()));
            assert!(!tasks.is_empty(), "{} has no tasks", file.display());
            for task in &tasks {
                assert!(
                    !task.id.trim().is_empty(),
                    "{} has empty id",
                    file.display()
                );
                assert!(
                    !task.prompt.trim().is_empty(),
                    "{} has empty prompt",
                    file.display()
                );
                assert!(
                    !task.verify_cmd.trim().is_empty(),
                    "{} has empty verify_cmd",
                    file.display()
                );
                assert!(
                    !task.setup_files.is_empty(),
                    "{} has no setup files",
                    file.display()
                );
                for setup in &task.setup_files {
                    assert!(
                        !setup.path.trim().is_empty(),
                        "{} has a setup file with empty path",
                        file.display()
                    );
                }
            }
        }
    }
}
