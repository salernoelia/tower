//! Debug-build UI script used to verify the interface end to end without input automation.
//!
//! `TOWER_SCRIPT="wait:1500;select:2;view:film;shot:/tmp/a.png;quit" cargo run -- <folder>`

use super::*;

pub struct Script {
    steps: std::collections::VecDeque<String>,
    until: Option<Instant>,
    shot: Option<PathBuf>,
    /// Pointer events delivered with the next frame's raw input.
    pending: Vec<egui::Event>,
    mods: Modifiers,
}

impl Script {
    pub fn from_env() -> Option<Self> {
        let s = std::env::var("TOWER_SCRIPT").ok()?;
        Some(Self {
            steps: s.split(';').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
            until: None,
            shot: None,
            pending: Vec::new(),
            mods: Modifiers::NONE,
        })
    }

    pub fn feed(&mut self, raw: &mut egui::RawInput) {
        if !self.pending.is_empty() {
            raw.modifiers = self.mods;
            raw.events.append(&mut self.pending);
        } else {
            raw.modifiers = Modifiers::NONE;
        }
    }
}

impl TowerApp {
    pub(super) fn run_script(&mut self, ctx: &egui::Context) {
        let Some(mut sc) = self.script.take() else { return };
        ctx.request_repaint_after(Duration::from_millis(30));

        if let Some(path) = &sc.shot {
            let img = ctx.input(|i| {
                i.raw.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = img {
                let [w, h] = img.size;
                let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, bytes) {
                    let _ = buf.save(path);
                    eprintln!("script: saved {}", path.display());
                }
                sc.shot = None;
            } else {
                self.script = Some(sc);
                return;
            }
        }
        if sc.until.is_some_and(|t| Instant::now() < t) {
            self.script = Some(sc);
            return;
        }
        sc.until = None;

        let Some(step) = sc.steps.pop_front() else { return };
        let (cmd, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        eprintln!("script: {step}");
        match cmd {
            "wait" => sc.until = Some(Instant::now() + Duration::from_millis(arg.parse().unwrap_or(500))),
            "select" => {
                let (a, b) = match arg.split_once('-') {
                    Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(0)),
                    None => (arg.parse().unwrap_or(0), arg.parse().unwrap_or(0)),
                };
                self.sel.clear();
                for i in a..=b {
                    if let Some(id) = self.view_ids.get(i).copied() {
                        self.sel.ids.insert(id);
                        self.sel.focus.get_or_insert(id);
                        self.sel.anchor.get_or_insert(id);
                    }
                }
                self.scroll_to_focus = true;
            }
            "view" => self.cmds.push(Cmd::View(if arg == "film" { ViewMode::Film } else { ViewMode::Grid })),
            "zoom" => {
                let fit = ctx.data(|d| d.get_temp::<f32>(Id::new("film_fit"))).unwrap_or(1.0);
                self.film.scale = Some(fit * arg.parse::<f32>().unwrap_or(2.0));
            }
            "pan" => {
                if let Some((x, y)) = arg.split_once(',') {
                    self.film.offset += vec2(x.parse().unwrap_or(0.0), y.parse().unwrap_or(0.0));
                }
            }
            "move" => {
                let ids = self.selected_in_order();
                self.finish_reorder(ids, arg.parse().unwrap_or(0));
            }
            "dialog" => self.cmds.push(match arg {
                "rename" => Cmd::Rename,
                "time" => Cmd::Time,
                "export" => Cmd::Export,
                _ => Cmd::Sheet,
            }),
            "template" => {
                if let Some(Dialog::Rename(d)) = &mut self.dialog {
                    d.spec.template = arg.to_string();
                    d.dirty = true;
                }
            }
            "close" => self.dialog = None,
            "apply" => {
                if let Some(Dialog::Rename(mut d)) = self.dialog.take() {
                    let inputs = self.rename_inputs(&d.ids);
                    d.preview = Some(ops::plan_rename(&d.spec, &inputs));
                    if !self.apply_rename(&d) {
                        self.dialog = Some(Dialog::Rename(d));
                    }
                }
            }
            "theme" => {
                self.config.theme = if arg == "dark" { AppTheme::Dark } else { AppTheme::Light };
            }
            "tile" => self.config.tile_size = arg.parse().unwrap_or(200.0),
            "key" => {
                let key = match arg {
                    "0" => Key::Num0, "1" => Key::Num1, "2" => Key::Num2, "3" => Key::Num3,
                    "4" => Key::Num4, "5" => Key::Num5, "cmd1" | "cmd2" => if arg == "cmd1" { Key::Num1 } else { Key::Num2 },
                    _ => Key::Escape,
                };
                let key = match arg { "right" => Key::ArrowRight, "left" => Key::ArrowLeft, "shift+right" => Key::ArrowRight, "shift+left" => Key::ArrowLeft, "cmdw" => Key::W, _ => key };
                let modifiers = if arg.starts_with("cmd") { Modifiers::COMMAND } else if arg.starts_with("shift") { Modifiers::SHIFT } else { Modifiers::NONE };
                ctx.input_mut(|i| i.events.push(egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers }));
            }
            "click" => {
                // click:<index>[,cmd|shift]
                let (i, m) = arg.split_once(',').unwrap_or((arg, ""));
                if let Some(id) = self.view_ids.get(i.parse::<usize>().unwrap_or(0)).copied() {
                    let mods = match m { "cmd" => Modifiers::COMMAND, "shift" => Modifiers::SHIFT, _ => Modifiers::NONE };
                    self.click_select(id, mods);
                }
            }
            "dump" => {
                let r: Vec<String> = self.selected_in_order().iter().filter_map(|id| self.lib.get(*id)).map(|i| format!("{}:{}", i.name, i.rating)).collect();
                eprintln!("script: ratings {}", r.join(" "));
            }
            "mouse" | "mclick" => {
                // mouse:x,y moves the pointer; mclick:x,y[,cmd] clicks there (points).
                let parts: Vec<&str> = arg.split(',').collect();
                let pos = egui::pos2(parts[0].parse().unwrap_or(0.0), parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(0.0));
                let modifiers = if parts.get(2) == Some(&"cmd") { Modifiers::COMMAND } else { Modifiers::NONE };
                sc.mods = modifiers;
                sc.pending.push(egui::Event::PointerMoved(pos));
                if cmd == "mclick" {
                    for pressed in [true, false] {
                        sc.pending.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers });
                    }
                }
            }
            "wheel" => {
                // wheel:x,y,lines[,cmd]
                let parts: Vec<&str> = arg.split(',').collect();
                let pos = egui::pos2(parts[0].parse().unwrap_or(0.0), parts[1].parse().unwrap_or(0.0));
                let dy: f32 = parts[2].parse().unwrap_or(1.0);
                let modifiers = if parts.get(3) == Some(&"cmd") { Modifiers::COMMAND } else { Modifiers::NONE };
                sc.mods = modifiers;
                sc.pending.push(egui::Event::PointerMoved(pos));
                sc.pending.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, dy), modifiers });
            }
            "dumptile" => eprintln!("script: tile {}", self.config.tile_size),
            "dumpfilm" => eprintln!("script: show_faces {} scale {:?}", self.config.show_faces, self.film.scale),
            "showfaces" => self.config.show_faces = arg != "off",
            "faces" => self.cmds.push(Cmd::IndexFaces),
            "people" => {
                let tri = |yes: &str, no: &str| if arg.contains(yes) { Tri::Yes } else if arg.contains(no) { Tri::No } else { Tri::Any };
                self.people = PeopleFilter { smile: tri("smiling", "notsmile"), eyes: tri("open", "closed") };
            }
            "rate" => self.cmds.push(Cmd::Rating(arg.parse().unwrap_or(0))),
            "reject" => self.cmds.push(Cmd::Reject),
            "rotate" => self.cmds.push(Cmd::Rotate(arg != "ccw")),
            "undo" => self.cmds.push(Cmd::Undo),
            "filter" => self.filter = match arg.parse::<u8>() {
                Ok(n) => RatingFilter::AtLeast(n),
                Err(_) => RatingFilter::All,
            },
            "shot" => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                sc.shot = Some(PathBuf::from(arg));
            }
            "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            other => eprintln!("script: unknown step {other}"),
        }
        self.script = Some(sc);
    }
}
