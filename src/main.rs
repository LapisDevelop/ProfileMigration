use clap::Parser;
use eframe::egui;
use flate2::read::GzDecoder;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(author, version, about = "ProfileMigration", long_about = None)]
struct CliArgs {
    #[arg(long, value_name = "WORLD_FOLDER", conflicts_with = "online_to_offline")]
    offline_to_online: Option<PathBuf>,

    #[arg(long, value_name = "WORLD_FOLDER", conflicts_with = "offline_to_online")]
    online_to_offline: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Debug)]
struct MojangProfile {
    id: String,
    name: String,
}

#[derive(Deserialize, Debug)]
struct UsercacheEntry {
    name: String,
    uuid: String,
}

struct AppLogger {
    logs: Arc<Mutex<String>>,
}

impl AppLogger {
    fn new(logs: Arc<Mutex<String>>) -> Self {
        Self { logs }
    }
    fn info(&self, msg: &str) {
        println!("{}", msg);
        if let Ok(mut l) = self.logs.lock() {
            l.push_string(format!("{}\n", msg));
        }
    }
}

trait PushStrExt {
    fn push_string(&mut self, s: String);
}
impl PushStrExt for String {
    fn push_string(&mut self, s: String) { self.push_str(&s); }
}

fn get_offline_uuid(username: &str) -> Uuid {
    let val = format!("OfflinePlayer:{}", username);
    let mut hasher = Md5::new();
    hasher.update(val.as_bytes());
    let mut hash = hasher.finalize();
    
    hash[6] = (hash[6] & 0x0f) | 0x30;
    hash[8] = (hash[8] & 0x3f) | 0x80;
    
    Uuid::from_bytes(hash.into())
}

fn extract_last_known_name(file_path: &Path) -> Option<String> {
    let file = std::fs::File::open(file_path).ok()?;
    let mut decoder = GzDecoder::new(file);
    let mut data = Vec::new();
    decoder.read_to_end(&mut data).ok()?;

    let pattern = b"\x08\x00\x0dlastKnownName";
    if let Some(idx) = data.windows(pattern.len()).position(|w| w == pattern) {
        let val_len_idx = idx + pattern.len();
        if val_len_idx + 2 <= data.len() {
            let len_bytes = [data[val_len_idx], data[val_len_idx + 1]];
            let val_len = u16::from_be_bytes(len_bytes) as usize;
            let name_idx = val_len_idx + 2;
            if name_idx + val_len <= data.len() {
                return String::from_utf8(data[name_idx..name_idx + val_len].to_vec()).ok();
            }
        }
    }
    None
}

fn load_local_usercache(world_dir: &Path) -> HashMap<String, String> {
    let mut cache = HashMap::new();
    let possible_paths = [
        world_dir.parent().unwrap_or(world_dir).join("usercache.json"),
        world_dir.join("usercache.json"),
    ];

    for path in &possible_paths {
        if path.exists() {
            if let Ok(file_content) = std::fs::read_to_string(path) {
                if let Ok(entries) = serde_json::from_str::<Vec<UsercacheEntry>>(&file_content) {
                    for entry in entries {
                        let norm_uid = entry.uuid.replace("-", "").to_lowercase();
                        cache.insert(norm_uid, entry.name);
                    }
                }
            }
        }
    }
    cache
}

fn discover_uuids(world_dir: &Path) -> HashSet<Uuid> {
    let mut found = HashSet::new();
    let paths = [
        world_dir.join("playerdata"),
        world_dir.join("stats"),
        world_dir.join("advancements"),
        world_dir.join("players").join("data"),
        world_dir.join("players").join("stats"),
        world_dir.join("players").join("advancements"),
    ];

    for dir in &paths {
        if dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(stem) = entry.path().file_stem().and_then(|s| s.to_str()) {
                        if let Ok(uid) = Uuid::parse_str(stem) {
                            found.insert(uid);
                        }
                    }
                }
            }
        }
    }
    found
}

async fn fetch_online_uuids_batch(usernames: Vec<String>, logger: &AppLogger) -> HashMap<String, Uuid> {
    let client = reqwest::Client::new();
    let url = "https://api.mojang.com/profiles/minecraft";
    let mut mapping = HashMap::new();

    for chunk in usernames.chunks(10) {
        match client.post(url).json(&chunk).send().await {
            Ok(resp) if resp.status() == 200 => {
                if let Ok(profiles) = resp.json::<Vec<MojangProfile>>().await {
                    for profile in profiles {
                        if let Ok(parsed_uid) = Uuid::parse_str(&profile.id) {
                            mapping.insert(profile.name.to_lowercase(), parsed_uid);
                        }
                    }
                }
            }
            Ok(resp) => logger.info(&format!("[API Error] Batch lookup failed: HTTP {}", resp.status())),
            Err(e) => logger.info(&format!("[Network Error] Failed resolving batch: {}", e)),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    mapping
}

async fn fetch_username_from_online_uuid(client: &reqwest::Client, sem: Arc<Semaphore>, online_uuid: Uuid, logger: &AppLogger) -> (Uuid, Option<String>) {
    let _permit = sem.acquire().await.unwrap();
    let url = format!("https://sessionserver.mojang.com/session/minecraft/profile/{}", online_uuid.simple());

    match client.get(&url).send().await {
        Ok(resp) if resp.status() == 200 => {
            if let Ok(profile) = resp.json::<MojangProfile>().await {
                return (online_uuid, Some(profile.name));
            }
        }
        Ok(resp) if resp.status() == 204 => logger.info(&format!("[Warning] Profile not found for UUID: {}", online_uuid)),
        Ok(resp) if resp.status() == 429 => logger.info("[Rate Limit] Hit Mojang session server rate limit."),
        Ok(resp) => logger.info(&format!("[API Error] HTTP status {} for UUID {}", resp.status(), online_uuid)),
        Err(e) => logger.info(&format!("[Network Error] Failed resolving UUID {}: {}", online_uuid, e)),
    }
    (online_uuid, None)
}

fn rename_player_files(world_dir: &Path, uuid_map: &HashMap<Uuid, Uuid>, logger: &AppLogger) {
    let targets = [
        world_dir.join("playerdata"),
        world_dir.join("stats"),
        world_dir.join("advancements"),
        world_dir.join("players").join("data"),
        world_dir.join("players").join("stats"),
        world_dir.join("players").join("advancements"),
    ];
    
    let mut changes_made = 0;

    for dir in &targets {
        if !dir.is_dir() { continue; }

        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(found_uuid) = Uuid::parse_str(stem) {
                        if let Some(new_uuid) = uuid_map.get(&found_uuid) {
                            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                            let new_file = dir.join(format!("{}.{}", new_uuid, ext));

                            if new_file.exists() {
                                let backup_file = dir.join(format!("{}.{}.bak", new_uuid, ext));
                                logger.info(&format!("[Conflict] Target exists. Backing up -> {:?}", backup_file.file_name().unwrap()));
                                let _ = std::fs::rename(&new_file, &backup_file);
                            }

                            if std::fs::rename(&path, &new_file).is_ok() {
                                logger.info(&format!(
                                    "[Renamed] {}/{} -> {}", 
                                    dir.file_name().unwrap().to_string_lossy(), 
                                    path.file_name().unwrap().to_string_lossy(), 
                                    new_uuid
                                ));
                                changes_made += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    logger.info(&format!("\n[Done] Successfully processed {} file modifications.", changes_made));
}

async fn process_offline_to_online(world_dir: PathBuf, logger: AppLogger) {
    logger.info(&format!("--- Processing Offline -> Online Conversion for: {:?} ---", world_dir.file_name().unwrap_or_default()));
    let discovered = discover_uuids(&world_dir);
    if discovered.is_empty() {
        logger.info("No player files found to convert in the layout target zones.");
        return;
    }

    let usercache = load_local_usercache(&world_dir);
    let mut resolved_names = HashMap::new();

    for uid in discovered {
        let norm_hex = uid.simple().to_string().to_lowercase();
        let mut name = usercache.get(&norm_hex).cloned();

        if name.is_none() {
            let possible_dat_paths = [
                world_dir.join("playerdata").join(format!("{}.dat", uid)),
                world_dir.join("players").join("data").join(format!("{}.dat", uid)),
                world_dir.join("players").join("data").join(format!("{}.data", uid)),
            ];

            for path in &possible_dat_paths {
                if path.exists() {
                    if let Some(extracted) = extract_last_known_name(path) {
                        name = Some(extracted);
                        break;
                    }
                }
            }
        }

        if let Some(n) = name {
            resolved_names.insert(n, uid);
        } else {
            logger.info(&format!("[Skipped] Could not reverse offline UUID {} to a username.", uid));
        }
    }

    if resolved_names.is_empty() {
        logger.info("Aborting: Could not reverse map any usernames from local files.");
        return;
    }

    logger.info(&format!("Found {} username(s) locally. Querying Mojang for Online UUIDs...", resolved_names.len()));
    let online_mapping = fetch_online_uuids_batch(resolved_names.keys().cloned().collect(), &logger).await;

    let mut final_uuid_map = HashMap::new();
    for (name, old_offline_uid) in resolved_names {
        if let Some(new_online_uid) = online_mapping.get(&name.to_lowercase()) {
            final_uuid_map.insert(old_offline_uid, *new_online_uid);
        } else {
            logger.info(&format!("[Skipped] User '{}' has no registered online premium Mojang account.", name));
        }
    }

    if !final_uuid_map.is_empty() {
        rename_player_files(&world_dir, &final_uuid_map, &logger);
    } else {
        logger.info("No online UUIDs could be pulled to execute renaming operations.");
    }
}

async fn process_online_to_offline(world_dir: PathBuf, logger: AppLogger) {
    logger.info(&format!("--- Processing Online -> Offline Conversion for: {:?} ---", world_dir.file_name().unwrap_or_default()));
    let discovered = discover_uuids(&world_dir);
    if discovered.is_empty() {
        logger.info("No player files found to convert.");
        return;
    }

    logger.info(&format!("Found {} unique online UUIDs. Resolving usernames...", discovered.len()));
    let client = reqwest::Client::new();
    let sem = Arc::new(Semaphore::new(5));
    let mut tasks = Vec::new();

    for uid in discovered {
        let client_clone = client.clone();
        let sem_clone = sem.clone();
        let logger_ref = AppLogger::new(logger.logs.clone());
        tasks.push(tokio::spawn(async move {
            fetch_username_from_online_uuid(&client_clone, sem_clone, uid, &logger_ref).await
        }));
    }

    let mut final_uuid_map = HashMap::new();
    for task in tasks {
        if let Ok((online_uid, Some(username))) = task.await {
            let offline_uid = get_offline_uuid(&username);
            final_uuid_map.insert(online_uid, offline_uid);
            logger.info(&format!("[Mapped] {}: {} -> {}", username, online_uid, offline_uid));
        }
    }

    if !final_uuid_map.is_empty() {
        rename_player_files(&world_dir, &final_uuid_map, &logger);
    } else {
        logger.info("No conversions mapped successfully.");
    }
}

#[derive(PartialEq, Clone, Copy)]
enum ConversionMode { OfflineToOnline, OnlineToOffline }

struct GuiApp {
    world_path: String,
    mode: ConversionMode,
    logs: Arc<Mutex<String>>,
    is_running: Arc<Mutex<bool>>,
}

impl GuiApp {
    fn new() -> Self {
        Self {
            world_path: String::new(),
            mode: ConversionMode::OfflineToOnline,
            logs: Arc::new(Mutex::new(String::new())),
            is_running: Arc::new(Mutex::new(false)),
        }
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("ProfileMigration");
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.label("World Directory: ");
                ui.text_edit_singleline(&mut self.world_path);
                if ui.button("Browse...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.world_path = folder.to_string_lossy().into_owned();
                    }
                }
            });
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.label("Conversion Mode: ");
                ui.radio_value(&mut self.mode, ConversionMode::OfflineToOnline, "Offline -> Online");
                ui.radio_value(&mut self.mode, ConversionMode::OnlineToOffline, "Online -> Offline");
            });
            ui.add_space(15.0);

            let running = *self.is_running.lock().unwrap();

            if running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Conversion processing running... please wait.");
                });
            } else {
                if ui.button("Start Conversion").clicked() && !self.world_path.is_empty() {
                    let path = PathBuf::from(&self.world_path);
                    
                    if let Ok(mut l) = self.logs.lock() { l.clear(); }
                    *self.is_running.lock().unwrap() = true;

                    let logs_clone = self.logs.clone();
                    let is_running_clone = self.is_running.clone();
                    let ctx_clone = ctx.clone();
                    let is_offline_to_online = self.mode == ConversionMode::OfflineToOnline;

                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Runtime::new().unwrap();
                        rt.block_on(async {
                            let logger = AppLogger::new(logs_clone);
                            if is_offline_to_online {
                                process_offline_to_online(path, logger).await;
                            } else {
                                process_online_to_offline(path, logger).await;
                            }
                        });
                        *is_running_clone.lock().unwrap() = false;
                        ctx_clone.request_repaint();
                    });
                }
            }

            ui.add_space(10.0);
            ui.label("Execution Output Logs:");
            
            let mut log_text = self.logs.lock().unwrap().clone();
            egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut log_text)
                        .font(egui::TextStyle::Monospace)
                        .text_color(egui::Color32::LIGHT_GREEN)
                        .desired_rows(18)
                        .lock_focus(true)
                        .desired_width(f32::INFINITY)
                );
            });
        });
    }
}

fn main() {
    let args = std::env::args().collect::<Vec<String>>();
    
    if args.len() > 1 {
        let cli = CliArgs::parse();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let logger = AppLogger::new(Arc::new(Mutex::new(String::new())));

        rt.block_on(async {
            if let Some(path) = cli.offline_to_online {
                process_offline_to_online(path, logger).await;
            } else if let Some(path) = cli.online_to_offline {
                process_online_to_offline(path, logger).await;
            }
        });
    } else {
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([650.0, 500.0]),
            ..Default::default()
        };
        let _ = eframe::run_native(
            "ProfileMigration",
            options,
            Box::new(|_cc| Box::new(GuiApp::new())),
        );
    }
}
