//! Numbered images are grouped by output folder, job, stem and extension.
//! A hole means the file wasn't observed, never a fabricated scheduler state.
use super::*;
use std::collections::BTreeMap;

#[derive(PartialEq, Eq, Clone, Hash)]
struct Key {
    folder: PathBuf,
    job: String,
    prefix: String,
    ext: String,
}

struct Sequence {
    key: Key,
    images: BTreeMap<u64, RenderedObject>,
    newest: u64,
}

#[derive(Default)]
pub(super) struct Frames {
    sequences: Vec<Sequence>,
    selection: Option<Key>,
    pinned: Option<u64>,
}

fn split_number(name: &str) -> Option<(&str, u64)> {
    let (stem, _) = name.rsplit_once('.')?;
    let prefix = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    Some((prefix, stem[prefix.len()..].parse().ok()?))
}

impl Frames {
    pub(super) fn unchanged(&self, path: &Path, outputs: &[RenderedObject]) -> bool {
        let Some(new) = outputs.iter().find(|obj| obj.path == path) else {
            return false;
        };
        self.sequences
            .iter()
            .any(|seq| seq.images.values().any(|obj| obj == new))
    }

    pub(super) fn update(&mut self, objects: &[RenderedObject]) {
        let mut groups = HashMap::<Key, usize>::new();
        let mut sequences = Vec::<Sequence>::new();
        // Input is newest first. Unnumbered stills form their own sequence.
        for object in objects
            .iter()
            .filter(|o| o.category == ObjectCategory::Image)
        {
            let (prefix, number) = split_number(&object.name).unwrap_or((&object.name, 0));
            let key = Key {
                folder: object.path.parent().unwrap_or(Path::new("")).to_owned(),
                job: object.job.clone(),
                prefix: prefix.into(),
                ext: object.ext.clone(),
            };
            let index = *groups.entry(key.clone()).or_insert_with(|| {
                sequences.push(Sequence {
                    key,
                    images: BTreeMap::new(),
                    newest: number,
                });
                sequences.len() - 1
            });
            let seq = &mut sequences[index];
            let latest = seq.images.get(&seq.newest);
            if latest
                .is_some_and(|last| (last.modified_ms, seq.newest) < (object.modified_ms, number))
            {
                seq.newest = number;
            }
            seq.images.entry(number).or_insert_with(|| object.clone());
        }
        self.sequences = sequences;
        if !self
            .sequences
            .iter()
            .any(|s| Some(&s.key) == self.selection.as_ref())
        {
            self.selection = None;
            self.pinned = None;
        }
    }
}

impl RendersView {
    pub(super) fn show_frames(&mut self, ui: &mut Ui, local: &str, open: &mut Option<PathBuf>) {
        let frames = &mut self.frames;
        ui.horizontal_wrapped(|ui| {
            ui.heading("Rendered frames");
            ui.weak(format!("Image sets · {}", frames.sequences.len()));
        });
        if frames.sequences.is_empty() {
            empty_note(
                ui,
                if self.heard_fast.is_none() {
                    "Looking for images…"
                } else {
                    "No images found in local or retrieved job outputs."
                },
            );
            ui.vertical_centered(|ui| {
                if ui.add(Button::new("View jobs")).clicked() {
                    self.page = Page::Jobs;
                }
            });
            return;
        }
        let mut index = frames
            .sequences
            .iter()
            .position(|s| Some(&s.key) == frames.selection.as_ref())
            .unwrap_or(0);
        let name = |s: &Sequence| {
            let pattern = if split_number(&s.images[&s.newest].name).is_none() {
                s.key.prefix.clone()
            } else {
                format!("{}#.{}", s.key.prefix, s.key.ext)
            };
            format!(
                "{}  /  {pattern}   ·   Files  {}",
                s.key.job,
                s.images.len()
            )
        };
        let prev = index;
        egui::ComboBox::from_id_salt("sequence")
            .width(ui.available_width() - 12.0)
            .selected_text(name(&frames.sequences[index]))
            .show_ui(ui, |ui| {
                for (i, s) in frames.sequences.iter().enumerate() {
                    ui.selectable_value(&mut index, i, name(s))
                        .on_hover_text(s.key.folder.display().to_string());
                }
            });
        let seq = &frames.sequences[index];
        if index != prev {
            frames.pinned = None;
        }
        frames.selection = Some(seq.key.clone());
        if frames.pinned.is_some_and(|n| !seq.images.contains_key(&n)) {
            frames.pinned = None;
        }
        let mut current = frames.pinned.unwrap_or(seq.newest);
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            let prev = seq.images.range(..current).next_back();
            let next = seq
                .images
                .range((
                    std::ops::Bound::Excluded(current),
                    std::ops::Bound::Unbounded,
                ))
                .next();
            if ui
                .add_enabled(prev.is_some(), Button::new("Previous"))
                .clicked()
            {
                frames.pinned = prev.map(|(&n, _)| n);
            }
            if ui
                .add_enabled(next.is_some(), Button::new("Next"))
                .clicked()
            {
                frames.pinned = next.map(|(&n, _)| n);
            }
            if ui
                .selectable_label(frames.pinned.is_none(), "Follow newest")
                .clicked()
            {
                frames.pinned = None;
            }
            if ui.add(Button::new("Open folder")).clicked() {
                *open = Some(seq.key.folder.clone());
            }
        });
        current = frames.pinned.unwrap_or(seq.newest);
        let image = &seq.images[&current];
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            paint_object_card(
                ui,
                &ui.ctx().clone(),
                image,
                180.0,
                104.0,
                self.preferences.thumbnails,
                &mut self.thumbs,
                open,
            );
            ui.vertical(|ui| {
                ui.add_space(9.0);
                ui.add(
                    egui::Label::new(RichText::new(&image.name).font(theme::semibold(16.0)))
                        .truncate(),
                )
                .on_hover_text(image.path.display().to_string());
                ui.label(format!(
                    "{}   ·   {}   ·   {}",
                    image.computer,
                    format_bytes(image.size_bytes),
                    ago(Duration::from_millis(
                        now_ms().saturating_sub(image.modified_ms)
                    ))
                ));
                if !image.supports_thumbnail() {
                    ui.weak("Open the file in its default viewer for a preview.");
                }
                if ui.add(Button::new("Open image")).clicked() {
                    *open = Some(image.path.clone());
                }
            });
        });
        ui.add_space(7.0);
        let min = *seq.images.first_key_value().unwrap().0;
        let max = *seq.images.last_key_value().unwrap().0;
        let dense = max - min < MAX_FRAMES as u64;
        let numbers: Vec<_> = if dense {
            (min..=max).collect()
        } else {
            seq.images.keys().copied().collect()
        };
        let gaps = numbers.len() - seq.images.len();
        if gaps > 0 {
            ui.weak(format!("Gaps in the observed sequence · {gaps}"));
        }
        if !dense {
            ui.weak("Wide frame range · Showing observed files only");
        }
        let mut colors = BTreeMap::new();
        for obj in seq.images.values() {
            colors
                .entry(&obj.computer)
                .or_insert_with(|| dashboard::machine_color(&self.peers, &obj.computer, local));
        }
        ui.horizontal_wrapped(|ui| {
            for (machine, color) in &colors {
                ui.colored_label(*color, machine.as_str());
            }
        });
        let cell_width = (max.to_string().len() as f32 * 8.0 + 14.0).max(48.0);
        let columns = (ui.available_width() / (cell_width + 4.0)).floor().max(1.0) as usize;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            for row in numbers.chunks(columns) {
                ui.horizontal(|ui| {
                    for &n in row {
                        let obj = seq.images.get(&n);
                        let color = obj.map_or(theme::FAINT, |o| colors[&o.computer]);
                        let text = if split_number(&image.name).is_some() {
                            format!("{n:03}")
                        } else {
                            "Still".into()
                        };
                        let button = egui::Button::new(
                            RichText::new(text).font(theme::mono(11.5)).color(color),
                        )
                        .fill(if obj.is_some() {
                            theme::BG.lerp_to_gamma(color, 0.14)
                        } else {
                            theme::BG
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if n == current {
                                theme::TEXT
                            } else {
                                theme::LINE_STRONG
                            },
                        ))
                        .min_size(vec2(cell_width, 27.0));
                        let response = ui.add_enabled(obj.is_some(), button);
                        if let Some(obj) = obj {
                            if response
                                .on_hover_text(format!("{} · {}", obj.name, obj.computer))
                                .clicked()
                            {
                                frames.pinned = Some(n);
                            }
                        } else {
                            response.on_disabled_hover_text("No observed file");
                        }
                    }
                });
            }
        });
        ui.weak(format!(
            "Local and retrieved outputs · Up to {MAX_FRAMES} recent files"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_numbered_images_and_preserves_a_selection_across_refresh() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "a_0001.png",
            "a_0003.png",
            "a_0004.exr",
            "still.jpg",
            "scene.blend",
        ] {
            fs::write(dir.path().join(name), b"image").unwrap();
        }
        let mut objects = Vec::new();
        scan_out_dir(
            dir.path(),
            "Dawn",
            "desktop",
            1,
            &mut HashSet::new(),
            &mut objects,
        );
        let mut state = Frames::default();
        state.update(&objects);
        assert_eq!(state.sequences.len(), 3);
        let seq = state.sequences.iter().find(|s| s.key.ext == "png").unwrap();
        assert_eq!(seq.images.keys().copied().collect::<Vec<_>>(), [1, 3]);
        state.selection = Some(seq.key.clone());
        state.pinned = Some(1);
        objects.reverse();
        state.update(&objects);
        assert_eq!(state.pinned, Some(1));
        state.update(&[]);
        assert!(state.pinned.is_none());
        assert_eq!(split_number("scene.0100.exr"), Some(("scene.", 100)));
        assert_eq!(split_number("scene10.final.png"), None);
        assert_eq!(split_number("x18446744073709551616.png"), None);
    }
}
