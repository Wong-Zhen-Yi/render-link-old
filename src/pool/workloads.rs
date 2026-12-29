//! Scheduling estimates, shared by the CLI, MCP server and load guard.
//! A kind describes the command's resource needs, not what's installed on a host.

use serde::{Deserialize, Serialize};

/// Maximum RAM reservation (MiB) a job may request to qualify as "simple".
pub const SIMPLE_MAX_RAM_MIB: u64 = 2560;
/// Maximum VRAM reservation (MiB) a job may request to qualify as "simple".
pub const SIMPLE_MAX_VRAM_MIB: u64 = 1536;

/// Quantitative limits defining what "simple jobs" means across the scheduler,
/// load guard, worker script, CLI, MCP server, and desktop monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleJobLimits {
    pub max_ram_mib: u64,
    pub max_vram_mib: u64,
    pub allow_whole_gpu: bool,
    pub allow_unreal: bool,
}

impl SimpleJobLimits {
    pub const DEFAULT: Self = Self {
        max_ram_mib: SIMPLE_MAX_RAM_MIB,
        max_vram_mib: SIMPLE_MAX_VRAM_MIB,
        allow_whole_gpu: false,
        allow_unreal: false,
    };

    pub const SUMMARY: &'static str =
        "<= 2,560 MiB RAM, <= 1,536 MiB VRAM, no whole-GPU, no Unreal";
}

impl Default for SimpleJobLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Workload {
    pub kind: &'static str,
    pub tier: &'static str,
    pub reserve_ram_mib: u64,
    pub reserve_vram_mib: u64,
    pub jobs: &'static str,
}

const fn is_unreal_kind(kind: &str) -> bool {
    let bytes = kind.as_bytes();
    bytes.len() >= 6
        && bytes[0] == b'u'
        && bytes[1] == b'n'
        && bytes[2] == b'r'
        && bytes[3] == b'e'
        && bytes[4] == b'a'
        && bytes[5] == b'l'
}

const fn profile(kind: &'static str, ram: u64, vram: u64, jobs: &'static str) -> Workload {
    let tier = if ram <= SIMPLE_MAX_RAM_MIB && vram <= SIMPLE_MAX_VRAM_MIB && !is_unreal_kind(kind)
    {
        "simple"
    } else {
        "heavy"
    };
    Workload {
        kind,
        tier,
        reserve_ram_mib: ram,
        reserve_vram_mib: vram,
        jobs,
    }
}

/// Checks whether a job fits within the quantified simple-job limits.
pub fn check_simple_job(
    reserve_ram_mib: u64,
    reserve_vram_mib: u64,
    whole_gpu: bool,
    is_unreal: bool,
) -> Result<(), String> {
    if is_unreal {
        return Err("Unreal Engine jobs are excluded in simple-only mode".to_owned());
    }
    if whole_gpu {
        return Err("whole-GPU jobs are excluded in simple-only mode".to_owned());
    }
    if reserve_ram_mib > SIMPLE_MAX_RAM_MIB {
        return Err(format!(
            "requests {reserve_ram_mib} MiB RAM (simple-job max is {SIMPLE_MAX_RAM_MIB} MiB)"
        ));
    }
    if reserve_vram_mib > SIMPLE_MAX_VRAM_MIB {
        return Err(format!(
            "requests {reserve_vram_mib} MiB VRAM (simple-job max is {SIMPLE_MAX_VRAM_MIB} MiB)"
        ));
    }
    Ok(())
}

pub(crate) const PROFILES: &[Workload] = &[
    profile(
        "bob",
        2048,
        0,
        "Bob solid checks, procedural parts, GLB exports and CPU previews",
    ),
    profile(
        "mesh",
        2048,
        0,
        "Mesh checks, LOD generation and glTF compression",
    ),
    profile(
        "rig",
        4096,
        0,
        "Skeleton fitting, skin weights and rig exports",
    ),
    profile(
        "motion",
        2048,
        0,
        "Clip retargeting, pose sweeps and clearance tests",
    ),
    profile(
        "render",
        2560,
        3500,
        "Still images, character previews and turntables",
    ),
    profile("bake", 2560, 3500, "Texture, lighting and material bakes"),
    profile(
        "unreal-build",
        3072,
        0,
        "Unreal C++ builds and shader compilation",
    ),
    profile(
        "unreal-headless",
        5120,
        0,
        "Unreal NullRHI imports, commandlets and log-only tests",
    ),
    profile(
        "unreal",
        6144,
        4000,
        "Unreal screenshots, cinematics and gameplay captures",
    ),
    profile(
        "llm",
        4096,
        6144,
        "Local text inference for dialogue drafts and script checks",
    ),
    profile(
        "voice",
        4096,
        4096,
        "Speech synthesis with a configured local voice model",
    ),
    profile(
        "audio",
        2048,
        0,
        "Dialogue edits, radio effects, film mixes and cue checks",
    ),
    profile("encode", 1024, 1500, "Video encoding and media conversion"),
    profile("build", 2560, 0, "Compilation and packaging"),
    profile("test", 1024, 0, "Automated checks and validation"),
    profile("compute", 1024, 0, "Other scripts and calculations"),
];

fn canonical(kind: &str) -> &str {
    match kind {
        "tts" => "voice",
        "rigging" => "rig",
        _ => kind,
    }
}

pub(super) fn defaults(kind: &str, big_box: bool, whole_gpu: bool) -> (u64, u64, u64) {
    let lower = kind.to_ascii_lowercase();
    let kind = match canonical(lower.trim()) {
        "blender" => "render",
        "cargo" => "build",
        "media" => "encode",
        kind => kind,
    };
    let (ram, vram) = PROFILES
        .iter()
        .find(|p| p.kind == kind)
        .map(|p| (p.reserve_ram_mib, p.reserve_vram_mib))
        .unwrap_or((1024, 0));
    let vram = if whole_gpu && kind == "unreal" {
        7500
    } else {
        vram
    };
    let limit = match kind {
        "unreal" | "unreal-headless" | "llm" | "voice" | "rig" => {
            if big_box {
                12288
            } else {
                8192
            }
        }
        "unreal-build" | "render" | "bake" | "build" | "bob" | "mesh" | "motion" | "audio" => {
            if big_box {
                12288
            } else {
                6144
            }
        }
        "encode" => 4096,
        _ => {
            if big_box {
                8192
            } else {
                4096
            }
        }
    };
    (ram, vram, limit)
}

// The submitting machine can be running a different OS from the worker.
fn basename(arg: &str) -> &str {
    arg.rsplit(['/', '\\'])
        .next()
        .unwrap_or(arg)
        .trim_matches(['{', '}', '"', '\''])
}

fn unreal_command(argv: &[String]) -> Option<&'static str> {
    let mut unreal = false;
    let mut headless = false;
    for (index, raw) in argv.iter().enumerate() {
        let arg = raw.to_ascii_lowercase();
        let name = basename(&arg);
        if name.starts_with("unrealbuildtool")
            || (name == "ue.sh"
                && argv
                    .get(index + 1)
                    .is_some_and(|s| s.eq_ignore_ascii_case("build")))
        {
            return Some("unreal-build");
        }
        unreal |= arg.contains("unrealeditor")
            || arg.contains("unrealbuildtool")
            || arg.contains("runuat")
            || name.ends_with(".uproject")
            || name == "ue.sh";
        headless |= arg == "-nullrhi";
    }
    unreal.then_some(if headless {
        "unreal-headless"
    } else {
        "unreal"
    })
}

pub(super) fn is_unreal_job(kind: &str, argv: &[String]) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "unreal" | "unreal-build" | "unreal-headless"
    ) || unreal_command(argv).is_some()
}

pub(super) fn infer_kind(argv: &[String], explicit: Option<&str>) -> String {
    if let Some(kind) = explicit.map(str::trim).filter(|k| !k.is_empty()) {
        let lower = kind.to_ascii_lowercase();
        let canonical = canonical(&lower);
        return if PROFILES.iter().any(|p| p.kind == canonical) {
            canonical
        } else {
            kind
        }
        .to_owned();
    }
    if let Some(kind) = unreal_command(argv) {
        return kind.to_owned();
    }
    let name = argv
        .first()
        .map(|s| basename(s).to_ascii_lowercase())
        .unwrap_or_default();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"))
        .unwrap_or(&name);
    match stem {
        "bob" => "bob",
        "blender" | "magick" => "render",
        "gltfpack" | "gltf-transform" => "mesh",
        "ollama" if argv.get(1).is_some_and(|s| s == "run") => "llm",
        "llama-cli" => "llm",
        "piper" => "voice",
        "ffmpeg" | "ffprobe" => "encode",
        "cargo" | "rustc" | "gcc" | "g++" | "clang" | "clang++" | "cmake" | "ninja" | "npm"
        | "pnpm" => "build",
        _ => "compute",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_classified_on_either_side_of_the_transport() {
        for (argv, kind) in [
            (vec![r"C:\Tools\BOB.exe", "codex"], "bob"),
            (vec!["{bob}", "codex"], "bob"),
            (vec!["gltf-transform.cmd", "inspect"], "mesh"),
            (
                vec!["dotnet", "UE/UnrealBuildTool.dll", "Test.uproject"],
                "unreal-build",
            ),
            (vec!["bash", r"Tools\ue.sh", "build"], "unreal-build"),
            (
                vec!["UnrealEditor-Cmd.exe", "Test.uproject", "-NullRHI"],
                "unreal-headless",
            ),
            (
                vec!["/opt/UE/UnrealEditor", "Test.uproject", "-game"],
                "unreal",
            ),
            (vec!["/bin/ollama", "run", "model"], "llm"),
            (vec!["ollama", "list"], "compute"),
            (vec!["piper.exe", "--model", "voice"], "voice"),
            (vec!["python", "rig.py"], "compute"),
        ] {
            let args = argv.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(infer_kind(&args, None), kind, "{args:?}");
        }
        assert_eq!(infer_kind(&["blender".into()], Some("Rigging")), "rig");
        assert_eq!(infer_kind(&["ffmpeg".into()], Some("audio")), "audio");
        assert_eq!(infer_kind(&[], Some("customTool")), "customTool");
    }

    #[test]
    fn simple_job_limits_quantify_simple_vs_heavy_workloads() {
        let simple_kinds: Vec<&str> = PROFILES
            .iter()
            .filter(|p| p.tier == "simple")
            .map(|p| p.kind)
            .collect();
        let heavy_kinds: Vec<&str> = PROFILES
            .iter()
            .filter(|p| p.tier == "heavy")
            .map(|p| p.kind)
            .collect();
        assert_eq!(
            simple_kinds,
            vec![
                "bob", "mesh", "motion", "audio", "encode", "build", "test", "compute"
            ]
        );
        assert_eq!(
            heavy_kinds,
            vec![
                "rig",
                "render",
                "bake",
                "unreal-build",
                "unreal-headless",
                "unreal",
                "llm",
                "voice"
            ]
        );
        assert!(check_simple_job(SIMPLE_MAX_RAM_MIB, SIMPLE_MAX_VRAM_MIB, false, false).is_ok());
        assert!(check_simple_job(SIMPLE_MAX_RAM_MIB + 1, 0, false, false).is_err());
        assert!(check_simple_job(1024, SIMPLE_MAX_VRAM_MIB + 1, false, false).is_err());
        assert!(check_simple_job(1024, 0, true, false).is_err());
        assert!(check_simple_job(1024, 0, false, true).is_err());
    }
}
