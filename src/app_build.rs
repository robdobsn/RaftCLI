
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::fs;
use std::io;
use std::path::Path;
#[cfg(unix)]
use nix::unistd::{getuid, getgid};
use crate::raft_cli_utils::{default_esp_idf_version, docker_status, docker_unavailable_message, utils_get_sys_type, write_build_info, read_build_info, BuildInfo, DockerStatus};
use crate::raft_cli_utils::check_app_folder_valid;
use crate::raft_cli_utils::{execute_and_capture_output, execute_and_capture_output_env};
use crate::raft_cli_utils::convert_path_for_docker;
use crate::raft_cli_utils::CommandError;
use crate::esp_idf::{self, IdfInstall, IdfKind, LocatorInputs, RequiredVersion};
use crate::app_libs::{check_docker_mount, DevLibLink};

/// Options which control which ESP-IDF is used for a build
#[derive(Debug, Clone, Default)]
pub struct IdfBuildOptions {
    /// -i option: find and use a local ESP-IDF of the required version
    pub use_local_idf: bool,
    /// -e option: path to an ESP-IDF folder (or the name of an EIM installation)
    pub idf_path_or_name: Option<String>,
    /// --idf-version option: overrides the version from features.cmake / Dockerfile
    pub idf_version: Option<String>,
    /// --eim-json option: location of the EIM manifest (eim_idf.json)
    pub eim_json: Option<String>,
}

/// Environment variable which passes the build variant to CMake (RaftCore's RaftBootstrapPhase2.cmake)
pub const RAFT_BUILD_VARIANT_ENV: &str = "RAFT_BUILD_VARIANT";

/// Build variant used when none is specified
pub const DEFAULT_BUILD_VARIANT: &str = "dev";

/// Build variant from the --release and --variant options: release for --release, otherwise the --variant name
/// (letters, digits, _ and - only, as it names files sdkconfig.<variant>.defaults) or dev
pub fn resolve_build_variant(release: bool, variant: Option<&str>) -> Result<String, String> {
    let name = match (release, variant) {
        (true, Some(v)) if v != "release" => return Err(format!("--release can't be used with --variant {}", v)),
        (true, _) => "release",
        (false, Some(v)) => v,
        (false, None) => DEFAULT_BUILD_VARIANT,
    };
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("Build variant \"{}\" is not valid - use letters, digits, _ and - only", name));
    }
    Ok(name.to_string())
}

pub fn build_raft_app(build_sys_type: &Option<String>, clean: bool, clean_only: bool, app_folder: String,
            force_docker_arg: bool, no_docker_arg: bool, build_variant: &str,
            idf_options: IdfBuildOptions)
                            -> Result<String, Box<dyn std::error::Error>> {

    // println!("Building the app in folder: {} clean {} clean_only {} no_docker_arg {}", app_folder, clean, clean_only, no_docker_arg);

    // Check the app folder is valid
    if !check_app_folder_valid(app_folder.clone()) {
        return Err(Box::new(std::io::Error::new(std::io::ErrorKind::Other, "Invalid app folder")));
    }

    // Determine the Systype to build
    let sys_type = utils_get_sys_type(build_sys_type, app_folder.clone());
    if sys_type.is_err() {
        return Err(Box::new(std::io::Error::new(std::io::ErrorKind::Other, "Error determining SysType")));
    }
    let sys_type = sys_type.unwrap();

    // Determine the ESP-IDF version required - this can be set for the SysType (or for all SysTypes) in
    // features.cmake and otherwise comes from the Dockerfile
    let required_version = esp_idf::get_required_version(&app_folder, &sys_type,
                idf_options.idf_version.as_deref(), &default_esp_idf_version())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    println!("Required ESP-IDF {} (from {})", required_version.as_written, required_version.source);

    // Warn if the project downloads a RaftBootstrap.cmake which doesn't match the RaftCore version it uses
    if let Some(warning) = crate::bootstrap_check::check_bootstrap_version(&app_folder, &sys_type) {
        println!("{}", warning);
    }

    // Read previous build information
    let build_info = read_build_info(&app_folder);

    // Flags indicating the build folder should be deleted
    let mut delete_build_folder = clean || clean_only;

    // A build folder configured with one version of the ESP-IDF can't be used with another - checked against the
    // version that will be used, once it is known (for a local build the ESP-IDF found may not be the required
    // version if one was specified with the -e option)
    let last_idf_version = build_info.idf_versions.get(&sys_type).cloned();

    // Libraries used from raftdevlibs - a broken link is an error (the build would otherwise quietly use the
    // remote library) and a change to which libraries are local needs a new build folder as CMake doesn't notice it
    let dev_libs = crate::app_libs::check_devlibs_for_build(&app_folder)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    let local_libs = dev_libs.local_names.join(",");

    // Projects created by an older "raft new" don't stop on a broken raftdevlibs/RaftCore link - offer to fix
    crate::project_update::check_for_build(&app_folder, &sys_type,
                dev_libs.links.iter().any(|link| link.name == "RaftCore"));
    // The sdkconfig depends on the build variant so a change of variant needs a new build folder
    if let Some(last_variant) = build_info.build_variants.get(&sys_type) {
        if *last_variant != build_variant && !delete_build_folder {
            println!("SysType {} was last built as the {} variant and the {} variant is being built so the build folder will be deleted",
                        sys_type, last_variant, build_variant);
            delete_build_folder = true;
        }
    }
    println!("Build variant {}", build_variant);

    if let Some(last_local_libs) = build_info.local_libs.get(&sys_type) {
        if *last_local_libs != local_libs && !delete_build_folder {
            let describe = |libs: &str| if libs.is_empty() { "none".to_string() } else { libs.to_string() };
            println!("The libraries used from raftdevlibs have changed since SysType {} was last built ({} -> {}) so the build folder will be deleted",
                        sys_type, describe(last_local_libs), describe(&local_libs));
            delete_build_folder = true;
        }
    }

    // Determine if docker is to be used for build
    let mut no_docker = std::env::var("RAFT_NO_DOCKER").unwrap_or("false".to_string()) == "true";
    if no_docker_arg {
        no_docker = true;
    }

    // Determine if docker is to be forced for build
    let mut force_docker = std::env::var("RAFT_FORCE_DOCKER").unwrap_or("false".to_string()) == "true";
    if force_docker_arg {
        force_docker = true;
    }

    // Probe Docker once so we can give the user precise diagnostics.
    let docker = docker_status();
    let docker_ok = matches!(docker, DockerStatus::Available);

    // Apply saved build method preference if no explicit flags set
    if !no_docker_arg && !force_docker_arg && !idf_options.use_local_idf && idf_options.idf_path_or_name.is_none() {
        if let Some(ref last_method) = build_info.last_build_method {
            if last_method == "docker" {
                if docker_ok {
                    force_docker = true;
                } else {
                    println!("Warning: Previous build used Docker but Docker is not available, falling back to local IDF");
                    println!();
                    println!("{}", docker_unavailable_message(&docker));
                }
            } else if last_method == "local_idf" {
                no_docker = true;
            }
        }
    }

    // Handle building with or without docker
    let (build_result, actual_build_method, actual_idf_path, idf_path_was_explicit, built_idf_version) =
        if idf_options.use_local_idf || (idf_options.idf_path_or_name.is_some() && !force_docker)
                    || no_docker || (!docker_ok && !force_docker) {
        // (specifying an ESP-IDF with the -e option implies a local build)

        // Explicit path saved from a previous build (only used if there is no -e option)
        let saved_explicit = if build_info.last_idf_path_explicit { build_info.last_idf_path.clone() } else { None };

        // Build without docker
        let result = build_without_docker(app_folder.clone(), sys_type.clone(), clean, clean_only,
                    delete_build_folder, last_idf_version.as_deref(), &required_version, build_variant, &idf_options,
                    saved_explicit.clone());
        match result {
            Ok((output, install, built_version)) => {
                // The -e option (or a saved -e option which was used) is remembered for the next build
                let (path_to_save, explicit) = if let Some(ref explicit) = idf_options.idf_path_or_name {
                    (Some(explicit.clone()), true)
                } else if install.origin.contains("saved") {
                    (saved_explicit, true)
                } else {
                    (Some(install.idf_path.to_string_lossy().to_string()), false)
                };
                (Ok(output), "local_idf", path_to_save, explicit, built_version)
            }
            Err(e) => (Err(e), "local_idf", None, false, String::new())
        }
    } else if docker_ok {
        // Build with docker (always the required version)
        if idf_version_changed(&sys_type, last_idf_version.as_deref(), &required_version.for_cmake(), delete_build_folder) {
            delete_build_folder = true;
        }
        // The app folder is mounted at /project in the container
        if source_folder_changed(&app_folder, &sys_type, DOCKER_PROJECT_DIR, "Docker", delete_build_folder) {
            delete_build_folder = true;
        }
        let result = build_with_docker(app_folder.clone(), sys_type.clone(), clean, clean_only,
                    delete_build_folder, &required_version, build_variant, &dev_libs.links);
        (result, "docker", None, false, required_version.for_cmake())
    } else
    {
        // Docker was explicitly requested (via flag/env var) but is not available.
        eprintln!();
        eprintln!("Cannot build: Docker was requested but is not available.");
        eprintln!();
        eprintln!("{}", docker_unavailable_message(&docker));
        let result = Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "Docker is not available (see message above)",
        ));
        (result, "unknown", None, false, String::new())
    };

    // If the build failed, return the error
    if build_result.is_err() {
        return Err(Box::new(build_result.unwrap_err()));
    }

    // Save complete build info to raft.info file after successful build
    let mut idf_versions = HashMap::new();
    let mut local_libs_built = HashMap::new();
    let mut build_variants = HashMap::new();
    if !clean_only {
        // The version actually built with (which decides whether the build folder can be reused next time)
        idf_versions.insert(sys_type.clone(), built_idf_version);
        local_libs_built.insert(sys_type.clone(), local_libs);
        build_variants.insert(sys_type.clone(), build_variant.to_string());
    }
    let build_updates = BuildInfo {
        last_built_systype: Some(sys_type.clone()),
        last_build_method: Some(actual_build_method.to_string()),
        last_idf_path_explicit: idf_path_was_explicit,
        last_idf_path: actual_idf_path,
        idf_versions,
        local_libs: local_libs_built,
        build_variants,
        ..BuildInfo::default()
    };
    if let Err(e) = write_build_info(
        &app_folder,
        &build_updates,
    ) {
        println!("Warning: Failed to write raft.info file: {}", e);
    }

    Ok(build_result.unwrap().to_string())
}

// Build with docker and return output as a string
fn build_with_docker(project_dir: String, systype_name: String, clean: bool, clean_only: bool,
            delete_build_folder: bool, required_version: &RequiredVersion, build_variant: &str,
            dev_lib_links: &[DevLibLink]) -> Result<String, std::io::Error> {

    // Build with docker
    println!("Raft build SysType {} in {}{}",  systype_name, project_dir.clone(),
                    if clean { " (clean first)" } else { "" });

    // Decide how the Docker image is to be built so that it has the required ESP-IDF version
    // The project's Dockerfile is never modified - if it specifies a different version then a copy is generated
    let dockerfile_content = fs::read_to_string(Path::new(&project_dir).join("Dockerfile")).ok();
    let docker_plan = esp_idf::plan_docker_build(dockerfile_content.as_deref(), required_version)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    if let Some(ref note) = docker_plan.note {
        println!("Note: {}", note);
    }
    let mut docker_image_build_args: Vec<String> = vec!["build".to_string(), "-t".to_string(), docker_plan.image_tag.clone()];
    docker_image_build_args.extend(docker_plan.build_args.iter().cloned());
    if let Some(ref generated_dockerfile) = docker_plan.generated_dockerfile {
        // The generated Dockerfile is not placed in the SysType's build folder as that may be deleted by the build
        let generated_rel_path = format!("build/raft_docker/{}/Dockerfile", systype_name);
        let generated_path = Path::new(&project_dir).join(&generated_rel_path);
        if let Some(parent) = generated_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&generated_path, generated_dockerfile)?;
        println!("Using generated Dockerfile {}", generated_rel_path);
        docker_image_build_args.push("-f".to_string());
        docker_image_build_args.push(generated_rel_path);
    }
    docker_image_build_args.push(".".to_string());

    // Build the Docker image
    let docker_image_build_status = Command::new("docker")
        .current_dir(project_dir.clone())
        .args(docker_image_build_args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();

    let docker_image_build_status = match docker_image_build_status {
        Ok(s) => s,
        Err(e) => {
            eprintln!();
            eprintln!("Failed to invoke 'docker build': {}", e);
            eprintln!();
            eprintln!("{}", docker_unavailable_message(&docker_status()));
            return Err(std::io::Error::new(std::io::ErrorKind::Other,
                "Docker is not available (see message above)"));
        }
    };

    if !docker_image_build_status.success() {
        eprintln!();
        eprintln!("Docker image build failed.");
        let status = docker_status();
        if !matches!(status, DockerStatus::Available) {
            eprintln!();
            eprintln!("{}", docker_unavailable_message(&status));
        }
        return Err(std::io::Error::new(std::io::ErrorKind::Other, "Docker image build command failed"));
    }

    // Execute the Docker command to build the app
    let build_dir = format!("./build/{}", systype_name);
    let absolute_project_dir = fs::canonicalize(project_dir.clone())?;
    let docker_compatible_project_dir = convert_path_for_docker(absolute_project_dir);
    let project_dir_full = format!("{}:{}", docker_compatible_project_dir?, DOCKER_PROJECT_DIR);

    // Command sequence
    let mut command_sequence = String::new();

    if delete_build_folder {
        command_sequence += format!("rm -rf ./{}; ", build_dir).as_str();
    }

    command_sequence += "idf.py -B ";
    command_sequence += &build_dir;

    // Only the app folder is mounted, so when it is a subfolder of a git repo ESP-IDF can't run git describe in the
    // container and the app version falls back to "1". Work the version out on the host and pass it in.
    if let Some(project_ver) = project_version_from_host(Path::new(&project_dir)) {
        println!("App version {}", project_ver);
        command_sequence += " -DPROJECT_VER=";
        command_sequence += &shell_single_quote(&project_ver);
    }

    if clean {
        command_sequence += " fullclean";
    }
    if !clean_only {
        command_sequence += " build";
    }

    // The required version is passed to CMake (which checks it against the ESP-IDF in use)
    let version_env = format!("{}={}", esp_idf::RAFT_ESP_IDF_VERSION_ENV, required_version.for_cmake());

    // Get current user and group IDs to run Docker with same permissions as host (Unix only)
    #[cfg(unix)]
    let user_group = format!("{}:{}", getuid(), getgid());

    let mut docker_run_args: Vec<String> = vec!["run".to_string(), "--rm".to_string()];

    // On Windows, Docker handles permissions differently, so we don't need --user flag
    #[cfg(unix)]
    docker_run_args.extend(["--user".to_string(), user_group]);

    let variant_env = format!("{}={}", RAFT_BUILD_VARIANT_ENV, build_variant);
    docker_run_args.extend(["-e".to_string(), version_env, "-e".to_string(), variant_env,
                    "-v".to_string(), project_dir_full]);

    // ESP-IDF and its submodules are owned by a different user in the container so git reports "dubious ownership"
    // (and IDF version lookups fail) - mark all repos as safe via env vars as this doesn't depend on HOME or the Dockerfile
    docker_run_args.extend(["-e".to_string(), "GIT_CONFIG_COUNT=1".to_string(),
                    "-e".to_string(), "GIT_CONFIG_KEY_0=safe.directory".to_string(),
                    "-e".to_string(), "GIT_CONFIG_VALUE_0=*".to_string()]);

    // Linked libraries in raftdevlibs point outside the project folder so they don't resolve in the container.
    // Each target is mounted over its link (Docker resolves the link within the container and mounts there).
    for link in dev_lib_links {
        check_docker_mount(link).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let host_path = convert_path_for_docker(link.resolved.clone())?;
        println!("Mounting linked library {} from {}", link.name, link.resolved.display());
        docker_run_args.extend(["-v".to_string(), format!("{}:/project/raftdevlibs/{}", host_path, link.name)]);
    }

    docker_run_args.extend(["-w".to_string(), "/project".to_string(), docker_plan.image_tag.clone(),
                    "/bin/bash".to_string(), "-c".to_string(), command_sequence]);

    // Print args
    // println!("Docker run args: {:?}", docker_run_args);

    // Execute the Docker command and capture its output
    let docker_command = "docker".to_string();
    match execute_and_capture_output(docker_command.clone(), &docker_run_args, project_dir.clone(), HashMap::new()) {
        Ok((output, success_flag)) => {
            if success_flag {
                // Success - return the output as a String
                Ok(output)
            } else {
                // If the command executed but was not successful, log the output and return an error
                eprintln!("Docker run failed but executed: {}", output);
                Err(io::Error::new(io::ErrorKind::Other, "Docker run executed with errors"))
            }
        },
        Err(e) => {
            // More granular error handling based on the CommandError enum
            let error_message = match e {
                CommandError::CommandNotFound(msg) => format!("Docker command not found: {}", msg),
                CommandError::ExecutionFailed(msg) => format!("Docker execution failed: {}", msg),
                CommandError::Other(io_err) => format!("An IO error occurred during Docker execution: {}", io_err),
            };
            eprintln!("Docker run failed: {}", error_message);
            Err(io::Error::new(io::ErrorKind::Other, error_message))
        }
    }
}

// Has the ESP-IDF version a SysType's build folder was configured with changed (reported if the folder wasn't
// going to be deleted anyway)
fn idf_version_changed(sys_type: &str, last_version: Option<&str>, version: &str, deleting_anyway: bool) -> bool {
    match last_version {
        Some(last_version) if last_version != version => {
            if !deleting_anyway {
                println!("The build folder for SysType {} was built with ESP-IDF {} and {} is now being used so it will be deleted",
                            sys_type, last_version, version);
            }
            true
        }
        _ => false,
    }
}

// Where the app folder is mounted in the Docker build container
const DOCKER_PROJECT_DIR: &str = "/project";

// The source folder a CMake build folder was configured for (from the content of its CMakeCache.txt)
fn cmake_cache_source_dir(cache_content: &str) -> Option<String> {
    cache_content.lines()
        .find_map(|line| line.strip_prefix("CMAKE_HOME_DIRECTORY:INTERNAL="))
        .map(|dir| dir.trim().to_string())
}

// A path in a form that can be compared: without Windows' \\?\ prefix, with forward slashes and without a trailing
// slash (and on Windows case-insensitive)
fn normalise_source_dir(dir: &str) -> String {
    // Slashes first, so that the extended-length prefix is removed however it is written (\\?\ or //?/)
    let dir = dir.replace('\\', "/");
    let dir = dir.strip_prefix("//?/").unwrap_or(&dir);
    let dir = dir.trim_end_matches('/');
    if cfg!(target_os = "windows") { dir.to_lowercase() } else { dir.to_string() }
}

// Was a SysType's build folder configured for a different source folder - which CMake refuses to use. This happens
// when switching between Docker builds (the app is at /project in the container) and local builds, or when the app
// folder has moved. Reported if the folder wasn't going to be deleted anyway.
fn source_folder_changed(app_folder: &str, sys_type: &str, source_dir: &str, build_kind: &str, deleting_anyway: bool) -> bool {
    let cache_path = Path::new(app_folder).join("build").join(sys_type).join("CMakeCache.txt");
    let configured_dir = match fs::read_to_string(&cache_path).ok().as_deref().and_then(cmake_cache_source_dir) {
        Some(dir) => dir,
        None => return false,
    };
    if normalise_source_dir(&configured_dir) == normalise_source_dir(source_dir) {
        return false;
    }
    if !deleting_anyway {
        println!("The build folder for SysType {} was configured for the source folder {} and this {} build uses {} so it will be deleted",
                    sys_type, configured_dir, build_kind, source_dir);
    }
    true
}

// Find the ESP-IDF to use for a local build
fn find_esp_idf(required_version: &RequiredVersion, idf_options: &IdfBuildOptions, saved_explicit: Option<String>)
            -> Result<IdfInstall, std::io::Error> {
    let is_windows = cfg!(target_os = "windows");
    let home_dir = dirs::home_dir();

    // ESP-IDFs installed using the Espressif Installation Manager (EIM) are listed in its manifest
    let (eim_manifest, eim_warning) = esp_idf::load_eim_manifest(idf_options.eim_json.as_deref());
    if let Some(warning) = eim_warning {
        println!("{}", warning);
    }

    let env_idf_path = std::env::var("IDF_PATH").ok();
    let locate_result = esp_idf::locate_esp_idf(&LocatorInputs {
        required: required_version,
        explicit: idf_options.idf_path_or_name.as_deref(),
        saved_explicit: saved_explicit.as_deref(),
        env_idf_path: env_idf_path.as_deref(),
        legacy_roots: esp_idf::default_legacy_roots(),
        eim_manifest: eim_manifest.as_ref(),
        eim_tools_folder: esp_idf::default_eim_tools_folder(is_windows, home_dir.as_deref()),
        eim_install_roots: esp_idf::default_eim_install_root(is_windows, home_dir.as_deref()).into_iter().collect(),
        is_windows,
    });

    // A saved -e option of another version (or that no longer exists) isn't used, and is forgotten after the build
    if let (Some(saved), Ok(install)) = (saved_explicit.as_deref(), &locate_result) {
        if idf_options.idf_path_or_name.is_none() && install.kind != IdfKind::ActiveEnv && !install.origin.contains("saved") {
            println!("The ESP-IDF {} (from an earlier -e option) isn't ESP-IDF {} (or no longer exists) so it isn't used", saved, required_version.as_written);
        }
    }

    locate_result.map_err(|e| {
        let mut message = e.message.clone();
        if idf_options.idf_path_or_name.is_some() && e.found.is_empty() {
            // The -e option didn't identify an ESP-IDF (nothing else is searched when it is used)
            eprintln!("{}", message);
            return io::Error::new(io::ErrorKind::Other, e.message);
        }
        if e.found.is_empty() {
            message += "\nNo ESP-IDF installations were found";
        } else {
            message += "\nESP-IDF installations found:";
            for install in &e.found {
                message += &format!("\n  {}", install.describe());
            }
        }
        message += &format!("\nTo install it with the Espressif Installation Manager use: eim install -i v{}", required_version.as_written);
        message += "\nAlternatively build using Docker (--docker) or specify an ESP-IDF using the -e option";
        eprintln!("{}", message);
        io::Error::new(io::ErrorKind::Other, e.message)
    })
}

// Build without docker
fn build_without_docker(project_dir: String, systype_name: String, clean: bool, clean_only: bool,
    delete_build_folder: bool, last_idf_version: Option<&str>, required_version: &RequiredVersion, build_variant: &str,
    idf_options: &IdfBuildOptions, saved_explicit: Option<String>) -> Result<(String, IdfInstall, String), std::io::Error> {

    // Debug
    println!(
        "Raft build SysType {} in {}{} (no Docker)",
        systype_name,
        project_dir,
        if clean { " (clean first)" } else { "" }
    );

    // Folders
    let build_dir = format!("build/{}", systype_name);

    // Find the ESP-IDF to use
    let install = find_esp_idf(required_version, idf_options, saved_explicit)?;
    println!("Using {}", install.describe());

    // The version passed to CMake (which checks it against the ESP-IDF in use) is the required version unless
    // an ESP-IDF of a different version has been specified explicitly
    let mut version_for_cmake = required_version.for_cmake();
    if let Some(install_version) = install.version {
        if !required_version.matches(&install_version) {
            println!("Warning: ESP-IDF {} is required (from {}) but the ESP-IDF specified is version {}",
                        required_version.as_written, required_version.source, install_version);
            version_for_cmake = install_version.to_string();
        }
    }

    // Delete the build folder if required, or if it was configured with another version of the ESP-IDF
    let delete_build_folder = idf_version_changed(&systype_name, last_idf_version, &version_for_cmake, delete_build_folder)
                || delete_build_folder;
    let local_source_dir = fs::canonicalize(&project_dir)?.to_string_lossy().to_string();
    let delete_build_folder = source_folder_changed(&project_dir, &systype_name, &local_source_dir, "local",
                delete_build_folder) || delete_build_folder;
    if delete_build_folder {
        let build_dir_full = format!("{}/{}", project_dir.clone(), build_dir);
        if Path::new(&build_dir_full).exists() {
            fs::remove_dir_all(&build_dir_full)?;
        }
    }

    // Get the environment and the command needed to run idf.py
    let run_setup = esp_idf::prepare_idf_run(&install).map_err(|e| {
        let hint = match install.kind {
            IdfKind::Eim { .. } => "",
            _ => " - if this ESP-IDF was downloaded manually then run its install script (install.sh / install.bat)",
        };
        io::Error::new(io::ErrorKind::Other, format!("{}{}", e, hint))
    })?;
    let mut idf_env_vars_to_add = run_setup.env_vars;
    idf_env_vars_to_add.insert(esp_idf::RAFT_ESP_IDF_VERSION_ENV.to_string(), version_for_cmake.clone());
    idf_env_vars_to_add.insert(RAFT_BUILD_VARIANT_ENV.to_string(), build_variant.to_string());

    // IDF args in a vector of Strings
    let mut idf_run_args = run_setup.leading_args;
    idf_run_args.push("-B".to_string());
    idf_run_args.push(build_dir);
    if clean {
        idf_run_args.push("fullclean".to_string());
    }
    if !clean_only {
        idf_run_args.push("build".to_string());
    }

    // Execute the command and handle the output
    match execute_and_capture_output_env(run_setup.program.clone(), &idf_run_args, project_dir.clone(), idf_env_vars_to_add,
                &run_setup.env_vars_to_remove) {
        Ok((output, success_flag)) => {
            if success_flag {
                Ok((output, install, version_for_cmake)) // Return the output directly
            } else {
                // If the command executed but failed, provide detailed feedback
                eprintln!("idf.py build executed but failed: {}", output);
                Err(io::Error::new(io::ErrorKind::Other, "idf.py build executed with errors"))
            }
        },
        Err(e) => {
            // Detailed error handling based on the failure
            let error_message = match e {
                CommandError::CommandNotFound(msg) => {
                    // Check if the error is due to the idf.py command not being found
                    if msg.contains("idf.py") {
                        "idf.py command was not found - see https://docs.espressif.com/projects/esp-idf/en/stable/esp32/get-started/index.html".to_string()
                    } else {
                        format!("Command not found: {}", msg)
                    }
                },
                CommandError::ExecutionFailed(msg) => format!("Execution failed: {}", msg),
                CommandError::Other(io_err) => format!("An IO error occurred: {}", io_err),
            };
            eprintln!("idf.py build failed: {}", error_message);
            Err(io::Error::new(io::ErrorKind::Other, error_message))
        }
    }
}

/// The app version ESP-IDF would choose if it could see the whole git repo, worked out on the host.
///
/// ESP-IDF uses PROJECT_VER if defined, else the first line of version.txt in the project folder, else
/// `git describe --always --tags --dirty` run in the project folder. A Docker build mounts only the app folder, so
/// for an app in a subfolder of a repo git describe fails in the container and the version becomes "1".
///
/// Passing the result as -DPROJECT_VER keeps the same order of precedence:
/// - version.txt is read here, so it still wins (PROJECT_VER, once defined, stops ESP-IDF reading it)
/// - a set(PROJECT_VER ...) in the project's CMakeLists.txt is a normal variable and still wins over the cache entry
/// Returns None if neither source gives a version, so ESP-IDF's own fallback still applies.
fn project_version_from_host(project_dir: &Path) -> Option<String> {
    if let Ok(contents) = fs::read_to_string(project_dir.join("version.txt")) {
        let first_line = contents.lines().next().unwrap_or("").trim();
        if !first_line.is_empty() {
            return Some(first_line.to_string());
        }
    }
    let output = Command::new("git")
        .args(["describe", "--always", "--tags", "--dirty"])
        .current_dir(project_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let describe = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if describe.is_empty() { None } else { Some(describe) }
}

/// Quote a string for a POSIX shell (the Docker build runs its command with bash -c)
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("raftcli_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").args(args).current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success();
        assert!(ok, "git {:?} failed", args);
    }

    #[test]
    fn build_folder_source_dir_from_cmake_cache() {
        let cache = "# This is the CMakeCache file.\nCMAKE_BUILD_TYPE:STRING=\n\
                     CMAKE_HOME_DIRECTORY:INTERNAL=/home/me/MyApp\nCMAKE_INSTALL_PREFIX:PATH=/usr/local\n";
        assert_eq!(cmake_cache_source_dir(cache).as_deref(), Some("/home/me/MyApp"));
        assert_eq!(cmake_cache_source_dir("CMAKE_HOME_DIRECTORY:INTERNAL=C:/Users/me/MyApp\r\n").as_deref(),
                    Some("C:/Users/me/MyApp"));
        assert_eq!(cmake_cache_source_dir("CMAKE_BUILD_TYPE:STRING=\n"), None);

        // CMake writes forward slashes; a canonical Windows path has backslashes and the \\?\ prefix
        assert_eq!(normalise_source_dir(r"\\?\C:\Users\me\MyApp"), normalise_source_dir("C:/Users/me/MyApp"));
        assert_eq!(normalise_source_dir("//?/C:/Users/me/MyApp"), normalise_source_dir("C:/Users/me/MyApp"));
        assert_eq!(normalise_source_dir(r"C:\Users\me\MyApp\"), normalise_source_dir("C:/Users/me/MyApp"));
        assert_eq!(normalise_source_dir("/project/"), "/project");
    }

    #[test]
    fn build_folder_deleted_when_source_dir_changes() {
        let app = temp_dir("source_dir");
        let app_str = app.to_str().unwrap();
        let canonical = fs::canonicalize(&app).unwrap().to_string_lossy().to_string();

        // No build folder (or no cache) - nothing to delete
        assert!(!source_folder_changed(app_str, "SysA", &canonical, "local", false));

        // Configured by a Docker build: a local build can't use it, a Docker build can
        let build = app.join("build").join("SysA");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("CMakeCache.txt"), "CMAKE_HOME_DIRECTORY:INTERNAL=/project\n").unwrap();
        assert!(source_folder_changed(app_str, "SysA", &canonical, "local", false));
        assert!(!source_folder_changed(app_str, "SysA", DOCKER_PROJECT_DIR, "Docker", false));

        // Configured by a local build: the other way round (CMake writes forward slashes and no \\?\ prefix)
        let cmake_form = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical).replace('\\', "/");
        fs::write(build.join("CMakeCache.txt"), format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", cmake_form)).unwrap();
        assert!(!source_folder_changed(app_str, "SysA", &canonical, "local", false));
        assert!(source_folder_changed(app_str, "SysA", DOCKER_PROJECT_DIR, "Docker", false));
        let _ = fs::remove_dir_all(&app);
    }

    #[test]
    fn project_version_from_git_tag_in_parent_repo() {
        // App in a subfolder of a repo - the case Docker builds couldn't see
        let repo = temp_dir("ver_git");
        let app = repo.join("MyFirmware");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("CMakeLists.txt"), "x").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&repo, &["tag", "v1.2.3"]);
        assert_eq!(project_version_from_host(&app).as_deref(), Some("v1.2.3"));

        // Uncommitted change
        fs::write(app.join("CMakeLists.txt"), "y").unwrap();
        assert_eq!(project_version_from_host(&app).as_deref(), Some("v1.2.3-dirty"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn project_version_txt_wins_over_git() {
        let repo = temp_dir("ver_txt");
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("version.txt"), "2.0.0\nignored\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&repo, &["tag", "v1.0.0"]);
        assert_eq!(project_version_from_host(&repo).as_deref(), Some("2.0.0"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn project_version_none_outside_git() {
        let dir = temp_dir("ver_none");
        // Skip if the temp folder happens to be inside a git repo
        if Command::new("git").args(["rev-parse"]).current_dir(&dir).stderr(Stdio::null()).status()
                .map(|s| s.success()).unwrap_or(false) {
            return;
        }
        assert_eq!(project_version_from_host(&dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_single_quote("v1.2.3-4-gabc"), "'v1.2.3-4-gabc'");
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn build_variant_from_options() {
        assert_eq!(resolve_build_variant(false, None).unwrap(), "dev");
        assert_eq!(resolve_build_variant(true, None).unwrap(), "release");
        assert_eq!(resolve_build_variant(false, Some("release")).unwrap(), "release");
        assert_eq!(resolve_build_variant(true, Some("release")).unwrap(), "release");
        assert_eq!(resolve_build_variant(false, Some("bench_2-x")).unwrap(), "bench_2-x");
        assert!(resolve_build_variant(true, Some("dev")).is_err());
        assert!(resolve_build_variant(false, Some("")).is_err());
        assert!(resolve_build_variant(false, Some("../x")).is_err());
        assert!(resolve_build_variant(false, Some("a b")).is_err());
    }
}
