//! Manim slide control: one slide per page, stepped like a deck.
//!
//! ```text
//!  forward:  unplayed ─► play ─► to the next stop ─► … ─► (end) next page, play its slide
//!  back:     to the previous stop ─► … ─► (start) previous page, its slide at the end
//! ```
//!
//! A slide reached by scrolling waits at its start for the first forward;
//! one reached by forward plays at once. A clicker sends forward and back,
//! so a lecture runs on two buttons.

// Imports
use crate::WidgetFlags;
use crate::engine::Engine;
use crate::manimslide::{Position, Step};
use crate::pens::PenStyle;
use crate::store::StrokeKey;
use crate::strokes::Stroke;
use p2d::bounding_volume::{Aabb, BoundingVolume};
use p2d::math::Vector2;
use rnote_compose::penevent::{KeyboardKey, ModifierKey};
use rnote_compose::shapes::Shapeable;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tracing::error;

/// Key that steps forward, with Shift back, as in the browser player.
const STEP_KEY: char = ' ';

/// What one button controlling the slide in view does next, e.g. on the projector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlideControl {
    /// Step forward: nothing runs, e.g. a slide halted at a stop.
    Next,
    /// Hold the animation running.
    Pause,
    /// Let the animation paused mid-way play on.
    Play,
}

/// What the lecturer's own screen shows of the slides the audience sees animate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename = "lecturer_slides")]
pub enum LecturerSlides {
    /// The finished slide, like presenter notes: what is coming and where to write.
    #[default]
    #[serde(rename = "end_state")]
    EndState,
    /// The same animation as the audience.
    #[serde(rename = "animate")]
    Animate,
}

/// Direction of a page step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageStep {
    Previous,
    Next,
}

impl Engine {
    /// Play the slide in view, finish it, or go on to the next page once it ended.
    pub fn slide_forward(&mut self) -> WidgetFlags {
        // A slide flipped, then scrolled away from, follows the setting again.
        let in_view = self.slide_in_view();
        self.slides.unflip_others(in_view);
        let Some(key) = in_view else {
            return self.slide_page_step(PageStep::Next);
        };

        if self.slides.position(key) == Position::Unplayed {
            return self.slide_play(key);
        }
        match self.slides.forward(key) {
            Step::Stay => self.slide_frames(),
            Step::Leave => self.slide_page_step(PageStep::Next),
        }
    }

    /// Rewind the slide in view, or go back a page when it is at its start.
    pub fn slide_back(&mut self) -> WidgetFlags {
        let in_view = self.slide_in_view();
        self.slides.unflip_others(in_view);
        let Some(key) = in_view else {
            return self.slide_page_step(PageStep::Previous);
        };

        if self.slides.position(key) == Position::Unplayed {
            return self.slide_page_step(PageStep::Previous);
        }
        match self.slides.back(key) {
            Step::Stay => redraw(),
            Step::Leave => self.slide_page_step(PageStep::Previous),
        }
    }

    /// Hold the slide in view at its current frame, or let a held one play on.
    pub fn slide_pause(&mut self) -> WidgetFlags {
        let Some(key) = self.slide_in_view() else {
            return WidgetFlags::default();
        };

        match self.slides.position(key) {
            Position::Playing => {
                self.slides.pause(key);
                redraw()
            }
            Position::Start | Position::Middle => {
                self.slides.resume(key);
                self.slide_frames()
            }
            Position::Unplayed | Position::End => WidgetFlags::default(),
        }
    }

    /// Whether the slide in view is held, so pausing would let it play on.
    pub fn slide_held(&self) -> bool {
        // Asked on every redraw: skip the search for the slide in view while none can be held.
        if !self.slides.any_played() {
            return false;
        }

        self.slide_in_view().is_some_and(|key| {
            matches!(
                self.slides.position(key),
                Position::Start | Position::Middle
            )
        })
    }

    /// Whether the lecturer's screen animates the slide in view; else it shows its end state.
    pub fn slide_animated_here(&self) -> bool {
        let setting = self.config.read().lecturer_slides;
        let Some(key) = self.slide_in_view() else {
            return setting == LecturerSlides::Animate;
        };
        self.slides.lecturer_animates(key, setting)
    }

    /// Animate the slide in view on the lecturer's screen against the setting, or stop it.
    /// Only this slide: stepping to another one follows the setting again.
    pub fn slide_flip_animated(&mut self) -> WidgetFlags {
        let Some(key) = self.slide_in_view() else {
            return WidgetFlags::default();
        };
        self.slides.flip(key);
        redraw()
    }

    /// What one control button does next for the slide in view.
    pub fn slide_control(&self) -> SlideControl {
        let Some(key) = self.slide_in_view() else {
            return SlideControl::Next;
        };
        if self.slides.position(key) == Position::Playing {
            return SlideControl::Pause;
        }
        if self.slides.paused_mid_part(key) {
            return SlideControl::Play;
        }
        SlideControl::Next
    }

    /// Step with the Space key: forward, with Shift back. `None` when the key is not for slides.
    ///
    /// The typewriter keeps Space for typing.
    pub fn slide_key(
        &mut self,
        key: &KeyboardKey,
        modifiers: &HashSet<ModifierKey>,
    ) -> Option<WidgetFlags> {
        if *key != KeyboardKey::Unicode(STEP_KEY)
            || self.current_pen_style_w_override() == PenStyle::Typewriter
            || modifiers.contains(&ModifierKey::KeyboardCtrl)
            || modifiers.contains(&ModifierKey::KeyboardAlt)
        {
            return None;
        }

        if modifiers.contains(&ModifierKey::KeyboardShift) {
            return Some(self.slide_back());
        }
        Some(self.slide_forward())
    }

    /// Whether a slide is playing, so views must redraw on every frame of their own screen.
    pub fn slides_playing(&self) -> bool {
        self.slides.playing()
    }

    /// Advance playing slides; call on every animation frame.
    pub fn slides_handle_frame(&mut self) -> WidgetFlags {
        self.slides_settle();
        let result = self.slides.frame();
        if result.playing {
            self.animation.claim_frame();
        }

        if !result.redraw {
            return WidgetFlags::default();
        }
        if !result.advance {
            return redraw();
        }
        redraw() | self.slide_page_step(PageStep::Next)
    }

    /// Only shown slides play and only slides around the lecturer's page stay loaded: a
    /// lecture through many slides neither keeps redrawing nor holds every slide it passed.
    ///
    /// ```text
    ///  row before     loaded: stepping back shows its end at once
    ///  row in view    plays
    ///  row after      loaded: stepping on plays at once
    ///  elsewhere      halted at its end, unloaded
    /// ```
    ///
    /// The audience page counts as shown, e.g. while it is locked.
    pub(super) fn slides_settle(&mut self) {
        let page = self.lecturer_page();
        let audience = self.audience_page();
        let row = Aabb::new(
            Vector2::new(self.document.x, page.mins[1]),
            Vector2::new(self.document.x + self.document.width, page.maxs[1]),
        );
        let shown = self.keys_centered_in(row);
        let audience_keys = self.keys_centered_in(audience);
        self.slides
            .halt_unshown(|key| shown.contains(&key) || audience_keys.contains(&key));

        let page_height = Vector2::new(0.0, page.extents()[1]);
        let rows_near = Aabb::new(row.mins - page_height, row.maxs + page_height);
        let near = self.keys_centered_in(rows_near);
        self.slides
            .forget_far(|key| near.contains(&key) || audience_keys.contains(&key));
    }

    /// Keys of the strokes whose center lies in `bounds`. A page sized slide touches the
    /// pages beside it, so touching does not count.
    fn keys_centered_in(&self, bounds: Aabb) -> HashSet<StrokeKey> {
        self.store
            .stroke_keys_as_rendered_intersecting_bounds(bounds)
            .into_iter()
            .filter(|&key| {
                self.store.get_stroke_ref(key).is_some_and(|stroke| {
                    let center = stroke.bounds().center();
                    center.cmpge(bounds.mins).all() && center.cmplt(bounds.maxs).all()
                })
            })
            .collect()
    }

    /// How the main canvas and the zoom window show slides.
    #[cfg(feature = "ui")]
    pub(crate) fn lecturer_slide_view(&self) -> crate::manimslide::SlideView {
        crate::manimslide::SlideView::Lecturer(self.config.read().lecturer_slides)
    }

    /// The live slide of the lecturer's page row: the one on that page, else the
    /// leftmost, e.g. while the lecturer looks at the notes column.
    fn slide_in_view(&self) -> Option<StrokeKey> {
        let center = self.lecturer_page().center();
        let page_height = self.document.config.format.height();
        let top = (center[1] / page_height).floor() * page_height;
        let row = Aabb::new(
            Vector2::new(self.document.x, top),
            Vector2::new(self.document.x + self.document.width, top + page_height),
        );

        let live: Vec<(StrokeKey, Aabb)> = self
            .store
            .stroke_keys_as_rendered_intersecting_bounds(row)
            .into_iter()
            .filter_map(|key| match self.store.get_stroke_ref(key) {
                Some(Stroke::VectorImage(image))
                    if image
                        .manim_slide
                        .as_ref()
                        .is_some_and(|source| !source.is_notes_copy()) =>
                {
                    let bounds = image.bounds();
                    let middle = (bounds.mins[1] + bounds.maxs[1]) * 0.5;
                    (middle >= row.mins[1] && middle < row.maxs[1]).then_some((key, bounds))
                }
                _ => None,
            })
            .collect();

        live.iter()
            .rev()
            .find(|(_, bounds)| bounds.contains_local_point(center))
            .or_else(|| {
                live.iter()
                    .min_by(|(_, a), (_, b)| a.mins[0].total_cmp(&b.mins[0]))
            })
            .map(|(key, _)| *key)
    }

    fn slide_play(&mut self, key: StrokeKey) -> WidgetFlags {
        let Some(Stroke::VectorImage(image)) = self.store.get_stroke_ref(key) else {
            return WidgetFlags::default();
        };
        let Some(source) = image.manim_slide.as_ref() else {
            return WidgetFlags::default();
        };

        if let Err(e) = self.slides.play(key, source) {
            error!("Playing Manim slide failed, Err: {e:?}");
            return WidgetFlags::default();
        }
        self.slide_frames()
    }

    /// Show the end state of the slide in view, as when stepping back onto it.
    fn slide_show_end(&mut self, key: StrokeKey) -> WidgetFlags {
        let Some(Stroke::VectorImage(image)) = self.store.get_stroke_ref(key) else {
            return WidgetFlags::default();
        };
        let Some(source) = image.manim_slide.as_ref() else {
            return WidgetFlags::default();
        };

        if let Err(e) = self.slides.show_end(key, source) {
            error!("Showing Manim slide failed, Err: {e:?}");
        }
        // A slide still decoding takes its end state on a later frame.
        self.slide_frames()
    }

    /// Forget the playback of slides the store no longer holds as played, after it changed
    /// as a whole (undo, redo, another document).
    pub(crate) fn slides_forget_stale(&mut self) {
        let store = &self.store;
        self.slides.forget_stale(|key| store.get_stroke_ref(key));
    }

    /// Start the frame loop of playing slides.
    fn slide_frames(&mut self) -> WidgetFlags {
        self.animation.claim_frame();
        redraw()
    }

    /// Move the lecturer's page to its neighbour: its slide plays, or shows its end going back.
    ///
    /// The view scrolls only to bring that page in whole, centering it. Example: a window
    /// showing pages 1 to 3 steps from page 1 to page 2 without moving.
    fn slide_page_step(&mut self, step: PageStep) -> WidgetFlags {
        let page_height = self.document.config.format.height();
        let shift = match step {
            PageStep::Previous => Vector2::new(0.0, -page_height),
            PageStep::Next => Vector2::new(0.0, page_height),
        };
        let page = self.lecturer_page();
        let target = Aabb::new(page.mins + shift, page.maxs + shift);

        let mut widget_flags = WidgetFlags::default();
        if !self.camera.viewport().contains(&target) {
            let offset = target.center() * self.camera.total_zoom() - self.camera.size() * 0.5;
            widget_flags |= self.camera_set_offset_expand(offset);
        }
        widget_flags |= self.present_page(target);

        // The page stepped to follows the setting, whatever the one left showed.
        let in_view = self.slide_in_view();
        self.slides.unflip_others(in_view);
        let Some(key) = in_view else {
            return widget_flags;
        };

        widget_flags
            | match step {
                PageStep::Next => self.slide_play(key),
                PageStep::Previous => self.slide_show_end(key),
            }
    }
}

fn redraw() -> WidgetFlags {
    WidgetFlags {
        redraw: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manimslide::SlideSource;
    use crate::store::chrono_comp::StrokeLayer;
    use crate::strokes::VectorImage;
    use std::time::Instant;

    /// A slide without stops: ManimGX creating a square, 1 s.
    fn single_slide() -> SlideSource {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/manimslide/take/single.take"
        );
        let take = std::fs::read(path).unwrap();
        SlideSource::from_take(&take, "Single".to_owned(), String::new()).unwrap()
    }

    /// An engine with two pages, slides on both, viewing the first.
    fn engine_with_slides() -> (Engine, [StrokeKey; 2]) {
        engine_with_slide_pages()
    }

    /// An engine with `N` pages, a slide on each, viewing the first.
    fn engine_with_slide_pages<const N: usize>() -> (Engine, [StrokeKey; N]) {
        let mut engine = Engine::default();
        let _ = engine.camera_set_size(Vector2::new(800.0, 600.0));
        let page = engine.document.config.format.size();
        engine.document.height = page[1] * N as f64;

        let keys = std::array::from_fn(|index| {
            let source = single_slide();
            let top = Vector2::new(0.0, page[1] * index as f64);
            let image = VectorImage::from_manim_slide(source, Aabb::new(top, top + page)).unwrap();
            engine
                .store
                .insert_stroke(Stroke::VectorImage(image), Some(StrokeLayer::Document))
        });

        let _ = engine.camera.set_viewport_center(page * 0.5);
        (engine, keys)
    }

    #[test]
    fn forward_plays_finishes_then_plays_the_next_page() {
        let (mut engine, [first, second]) = engine_with_slides();
        assert_eq!(engine.slide_in_view(), Some(first));
        assert_eq!(engine.slides.position(first), Position::Unplayed);

        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::Playing);

        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::End);

        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::End);
        assert_eq!(engine.slide_in_view(), Some(second));
        assert_eq!(engine.slides.position(second), Position::Playing);
    }

    #[test]
    fn back_rewinds_then_returns_to_the_previous_end() {
        let (mut engine, [first, second]) = engine_with_slides();
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();

        let _ = engine.slide_back();
        assert_eq!(engine.slides.position(second), Position::Start);

        let _ = engine.slide_back();
        assert_eq!(engine.slide_in_view(), Some(first));
        assert_eq!(engine.slides.position(first), Position::End);
    }

    #[test]
    fn page_steps_keep_a_page_in_view_where_it_is() {
        let (mut engine, [first, second]) = engine_with_slides();
        let page = engine.document.config.format.size();
        let _ = engine.camera_set_size(Vector2::new(page[0] * 1.2, page[1] * 2.5));
        let _ = engine
            .camera
            .set_viewport_center(Vector2::new(page[0] * 0.5, page[1]));
        let offset = engine.camera.offset();

        let _ = engine.present_touched(page * 0.5);
        assert_eq!(engine.slide_in_view(), Some(first));

        let _ = engine.slide_page_step(PageStep::Next);
        assert_eq!(engine.slide_in_view(), Some(second));
        assert_eq!(engine.audience_page().mins, Vector2::new(0.0, page[1]));
        assert_eq!(engine.camera.offset(), offset);
    }

    #[test]
    fn page_steps_center_the_neighbouring_page() {
        let (mut engine, [first, second]) = engine_with_slides();
        let page = engine.document.config.format.size();

        // Scrolled a little off the first page's center, still on it.
        let _ = engine
            .camera
            .set_viewport_center(Vector2::new(page[0] * 0.5, page[1] * 0.3));
        let _ = engine.slide_page_step(PageStep::Next);
        assert_eq!(engine.slide_in_view(), Some(second));
        assert!((engine.camera.viewport_center()[1] - page[1] * 1.5).abs() < 1e-6);

        let _ = engine.slide_page_step(PageStep::Previous);
        assert_eq!(engine.slide_in_view(), Some(first));
        assert!((engine.camera.viewport_center()[1] - page[1] * 0.5).abs() < 1e-6);
    }

    #[test]
    fn animating_here_lasts_for_the_slide_in_view() {
        let (mut engine, [first, second]) = engine_with_slides();
        assert!(!engine.slide_animated_here());

        let _ = engine.slide_flip_animated();
        assert!(engine.slide_animated_here());
        let _ = engine.slide_forward();
        assert!(engine.slide_animated_here());

        // The next slide follows the setting again, and so does the first once left.
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();
        assert_eq!(engine.slide_in_view(), Some(second));
        assert!(!engine.slide_animated_here());
        let _ = engine.slide_back();
        let _ = engine.slide_back();
        assert_eq!(engine.slide_in_view(), Some(first));
        assert!(!engine.slide_animated_here());

        // Flipped under the Animate setting, it shows the end state.
        engine.config.write().lecturer_slides = LecturerSlides::Animate;
        assert!(engine.slide_animated_here());
        let _ = engine.slide_flip_animated();
        assert!(!engine.slide_animated_here());
    }

    #[test]
    fn pause_holds_the_slide_until_resumed() {
        let (mut engine, [first, _]) = engine_with_slides();
        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::Playing);

        assert!(!engine.slide_held());
        let _ = engine.slide_pause();
        assert!(engine.slide_held());
        assert!(matches!(
            engine.slides.position(first),
            Position::Start | Position::Middle
        ));

        let _ = engine.slide_pause();
        assert_eq!(engine.slides.position(first), Position::Playing);
        assert!(!engine.slide_held());
    }

    #[test]
    fn notes_copies_stay_still_and_steps_go_by_row() {
        let (mut engine, [first, second]) = engine_with_slides();
        let page = engine.document.config.format.size();
        engine.document.width = page[0] * 2.0;

        let source = single_slide().into_notes_copy();
        let left = Vector2::new(page[0], 0.0);
        let image = VectorImage::from_manim_slide(source, Aabb::new(left, left + page)).unwrap();
        let copy = engine
            .store
            .insert_stroke(Stroke::VectorImage(image), Some(StrokeLayer::Document));

        // Looking at the copy in column 2 steps the live slide of the row.
        let _ = engine
            .camera
            .set_viewport_center(Vector2::new(page[0] * 1.5, page[1] * 0.5));
        assert_eq!(engine.slide_in_view(), Some(first));
        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::Playing);
        assert_eq!(engine.slides.position(copy), Position::Unplayed);

        // Stepping keeps the column: the next row's live slide plays.
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(second), Position::Playing);
        assert!(engine.camera.viewport_center()[0] > page[0]);
    }

    #[test]
    fn space_steps_except_while_typing() {
        let (mut engine, [first, _]) = engine_with_slides();
        let space = KeyboardKey::Unicode(STEP_KEY);

        assert!(engine.slide_key(&space, &HashSet::new()).is_some());
        assert_eq!(engine.slides.position(first), Position::Playing);

        let _ = engine.change_pen_style(PenStyle::Typewriter);
        assert!(engine.slide_key(&space, &HashSet::new()).is_none());
    }

    /// An engine viewing one slide, whose import is one undo step.
    fn engine_with_undoable_slide() -> (Engine, StrokeKey) {
        let mut engine = Engine::default();
        let _ = engine.camera_set_size(Vector2::new(800.0, 600.0));
        let page = engine.document.config.format.size();
        let _ = engine.camera.set_viewport_center(page * 0.5);
        let _ = engine.record(Instant::now());

        let key = insert_slide(&mut engine);
        let _ = engine.record(Instant::now());
        (engine, key)
    }

    fn insert_slide(engine: &mut Engine) -> StrokeKey {
        let page = engine.document.config.format.size();
        let image =
            VectorImage::from_manim_slide(single_slide(), Aabb::new(Vector2::ZERO, page)).unwrap();
        engine
            .store
            .insert_stroke(Stroke::VectorImage(image), Some(StrokeLayer::Document))
    }

    #[test]
    fn undone_slide_leaves_no_playback_behind() {
        let (mut engine, first) = engine_with_undoable_slide();
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();
        assert_eq!(engine.slides.position(first), Position::End);

        // The store hands the undone slide's key out again.
        let _ = engine.undo(Instant::now());
        let second = insert_slide(&mut engine);
        assert_eq!(second, first);

        assert_eq!(engine.slides.position(second), Position::Unplayed);
    }

    /// Run frames until the slide in view plays, once decoded in the background.
    fn play_decoded(engine: &mut Engine) {
        let _ = engine.slide_forward();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !engine.slides_playing() && Instant::now() < deadline {
            let _ = engine.slides_handle_frame();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn control_steps_unless_an_animation_runs_or_is_paused() {
        let (mut engine, _) = engine_with_slides();
        assert_eq!(engine.slide_control(), SlideControl::Next);

        play_decoded(&mut engine);
        assert_eq!(engine.slide_control(), SlideControl::Pause);

        // Paused mid-animation, it plays on; halted at its end, it steps.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let _ = engine.slide_pause();
        assert_eq!(engine.slide_control(), SlideControl::Play);
        let _ = engine.slide_pause();
        let _ = engine.slide_forward();
        assert_eq!(engine.slide_control(), SlideControl::Next);
    }

    #[test]
    fn playing_is_told_while_a_slide_plays() {
        let (mut engine, _) = engine_with_slides();
        assert!(!engine.slides_playing());

        // It plays once decoded in the background, from the frame it arrives on.
        let _ = engine.slide_forward();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !engine.slides_playing() && Instant::now() < deadline {
            let _ = engine.slides_handle_frame();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(engine.slides_playing());

        // Forward again finishes the slide.
        let _ = engine.slide_forward();
        assert!(!engine.slides_playing());
    }

    #[test]
    fn undone_slide_stops_playing() {
        let (mut engine, _) = engine_with_undoable_slide();
        let _ = engine.slide_forward();
        assert!(engine.slides.frame().playing);

        let _ = engine.undo(Instant::now());

        assert!(!engine.slides.frame().playing);
    }

    #[test]
    fn undoing_ink_keeps_the_slide_where_it_is() {
        let (mut engine, slide) = engine_with_undoable_slide();
        let _ = engine.slide_forward();
        let _ = engine.slide_forward();

        // Something else is added and undone: the slide itself is untouched.
        let _ = insert_slide(&mut engine);
        let _ = engine.record(Instant::now());
        let _ = engine.undo(Instant::now());

        assert_eq!(engine.slides.position(slide), Position::End);
    }

    /// Scrolled away from while playing: it would keep every view redrawing.
    #[test]
    fn a_slide_left_while_playing_halts_at_its_end() {
        let (mut engine, [first, _]) = engine_with_slides();
        let page = engine.document.config.format.size();
        play_decoded(&mut engine);
        assert!(engine.slides_playing());

        let _ = engine
            .camera
            .set_viewport_center(Vector2::new(page[0] * 0.5, page[1] * 1.5));
        let _ = engine.slides_handle_frame();

        assert!(!engine.slides_playing());
        assert_eq!(engine.slides.position(first), Position::End);
    }

    /// A lecture through many slides must not hold every slide it passed.
    #[test]
    fn slides_far_behind_are_unloaded() {
        let (mut engine, [first, _, _, _]) = engine_with_slide_pages();
        let page = engine.document.config.format.size();
        play_decoded(&mut engine);

        // One page on, the slide left stays ready for stepping back.
        let center = |row: f64| Vector2::new(page[0] * 0.5, page[1] * (row + 0.5));
        let _ = engine.camera.set_viewport_center(center(1.0));
        let _ = engine.update_content_rendering_current_viewport();
        assert_ne!(engine.slides.position(first), Position::Unplayed);

        let _ = engine.camera.set_viewport_center(center(3.0));
        let _ = engine.update_content_rendering_current_viewport();
        assert_eq!(engine.slides.position(first), Position::Unplayed);
    }
}
