use super::*;
use folio_input::{Device, Tool as PenTool};
fn app() -> Controller {
    Controller::open(std::env::temp_dir().join(format!("folio-app-{}", Id::new_v4()))).unwrap()
}
fn event(x: f32, y: f32, phase: Phase) -> PenEvent {
    PenEvent {
        device: Device::Tablet,
        tool: PenTool::Pen,
        phase,
        position: Point::new(x + 56., y + 36.),
        pressure: 0.75,
        tilt_x: 14.,
        tilt_y: -8.,
        buttons: 0,
        timestamp: (x * 8.) as u64,
    }
}
fn draw(a: &mut Controller) {
    a.pointer(event(20., 30., Phase::Down));
    for x in 21..100 {
        a.pointer(event(x as f32, 30., Phase::Move));
    }
    a.pointer(event(100., 30., Phase::Up));
}
#[test]
fn draw_edit_undo_save_reload() {
    let mut a = app();
    draw(&mut a);
    let s = match a.page().ordered_objects().next().unwrap().as_ref() {
        Object::Stroke(s) => s.clone(),
        _ => panic!(),
    };
    assert_eq!(s.raw.first().unwrap().tilt_x, 14.);
    a.set_tool(Tool::Eraser);
    a.select_all();
    assert_eq!(a.tool, Tool::Lasso);
    a.clear_selection();
    assert_eq!(a.tool, Tool::Eraser); // Select All borrowed the lasso.
    // A chosen selection tool stays chosen through Select All and clearing.
    a.set_tool(Tool::Rectangle);
    a.select_all();
    assert_eq!(a.tool, Tool::Rectangle);
    a.clear_selection();
    assert_eq!(a.tool, Tool::Rectangle);
    a.set_tool(Tool::Eraser);
    a.select_all();
    a.transform_selection(Transform::translate(10., 40.), "move");
    assert_eq!(a.page().objects[&s.id].transform().tx, 10.);
    a.undo();
    assert_eq!(a.page().objects[&s.id].transform(), Transform::default());
    a.redo();
    a.flush().unwrap();
    let id = a.active;
    let dir = a.data_dir.clone();
    drop(a);
    let a = Controller::open(dir).unwrap();
    assert_eq!(a.active, id);
    assert_eq!(a.page().objects[&s.id].transform().ty, 40.);
}
#[test]
fn erasing_is_one_command_and_cancel_is_safe() {
    let mut a = app();
    draw(&mut a);
    a.set_tool(Tool::Eraser);
    a.pointer(event(50., 30., Phase::Down));
    assert!(matches!(&a.interaction,Some(Interaction::Erase {ids,..})if !ids.is_empty()));
    a.cancel();
    assert_eq!(a.page().objects.len(), 1);
    a.pointer(event(50., 30., Phase::Down));
    a.pointer(event(50., 30., Phase::Up));
    assert!(a.page().objects.is_empty());
    a.undo();
    assert_eq!(a.page().objects.len(), 1);
}
#[test]
fn page_operations_and_note_ids() {
    let mut a = app();
    let first = a.active;
    a.add_page();
    assert_eq!(a.session().document.pages.len(), 2);
    a.delete_page();
    assert_eq!(a.session().document.pages.len(), 1);
    a.undo();
    assert_eq!(a.session().document.pages.len(), 2);
    a.create_note();
    assert_ne!(first, a.active);
    let trashed = a.active;
    a.switch_note(first);
    assert_eq!(a.session().document.pages.len(), 2);
    // Viewing a read-only document uses the hand only while it is shown.
    a.manage_note(trashed, NoteAction::Trash);
    a.set_tool(Tool::Rectangle);
    a.switch_note(trashed);
    assert_eq!((a.active, a.tool), (trashed, Tool::Hand));
    a.switch_note(first);
    assert_eq!(a.tool, Tool::Rectangle);
}
#[test]
fn context_paste_places_mixed_objects_at_anchor_and_undoes_once() {
    let mut a = app();
    draw(&mut a);
    a.add_text("Text".into(), Point::new(120., 170.));
    a.select_all();
    a.transform_selection(
        Transform::around(Point::new(0., 0.), 1.3, 0.2).compose(Transform::translate(60., 90.)),
        "Move originals",
    );
    let originals = a.page().objects.clone();
    // A context-menu press targets the transformed text box under it, keeps
    // a selection that already contains it, and keeps the selection when it
    // misses every text box and image.
    let (text, center) = originals
        .values()
        .find_map(|o| match o.as_ref() {
            Object::Text(t) => Some((t.id, t.transform.apply(t.rect.center()))),
            _ => None,
        })
        .unwrap();
    a.set_tool(Tool::Pen);
    a.clear_selection();
    assert!(a.select_for_context_menu(center));
    assert_eq!(a.session().selection, HashSet::from([text]));
    assert_eq!(a.tool, Tool::Lasso);
    a.select_all();
    assert!(a.select_for_context_menu(center));
    assert_eq!(a.session().selection.len(), 2);
    assert!(!a.select_for_context_menu(Point::new(2000., 2000.)));
    assert_eq!(a.session().selection.len(), 2);
    a.clear_selection();
    assert_eq!(a.tool, Tool::Pen);
    a.select_all();
    let clipboard = a.encode_clipboard().unwrap();
    let target = Point::new(450., 300.);
    a.paste_text_or_objects_at(clipboard.clone(), target);
    assert_eq!(a.page().objects.len(), 4);
    assert_eq!(a.session().selection.len(), 2);
    assert!(
        a.session()
            .selection
            .iter()
            .all(|id| !originals.contains_key(id))
    );
    let bounds = a.selection_bounds().unwrap();
    assert!((bounds.min.x - target.x).abs() < 0.01);
    assert!((bounds.min.y - target.y).abs() < 0.01);
    for (id, object) in &originals {
        assert_eq!(a.page().objects[id], *object);
    }
    a.undo();
    assert_eq!(a.page().objects, originals);
    a.redo();
    assert_eq!(a.page().objects.len(), 4);
    a.undo();
    a.paste_text_or_objects_at("Plain clipboard text".into(), target);
    let text = a.page().ordered_objects().last().unwrap();
    assert_eq!(text.bounds().min, target);
    a.undo();
    assert_eq!(a.page().objects, originals);
    // Ctrl+V with the pointer outside the window centers the text box in the
    // scrolled view and selects it.
    a.cursor = None;
    a.session_mut().viewport = Viewport {
        zoom: 1.,
        pan: Point::new(0., -500.),
        rotation: 0.,
    };
    a.paste_text_or_objects("Plain clipboard text".into());
    let id = *a.session().selection.iter().next().unwrap();
    assert_eq!(a.page().objects[&id].bounds().min, Point::new(220., 720.));
    a.undo();
    assert_eq!(a.page().objects, originals);
    a.redo();
    assert_eq!(a.page().objects[&id].bounds().min, Point::new(220., 720.));
    a.undo();
    // Windows clipboard CRLF line endings still decode as Folio objects.
    let crlf = clipboard.replace('\n', "\r\n");
    a.paste_text_or_objects_at(crlf, target);
    assert_eq!(a.page().objects.len(), 4);
    a.undo();
    a.session_mut().document.metadata.trashed = true;
    a.paste_text_or_objects_at(clipboard, target);
    assert_eq!(a.page().objects, originals);
}
#[test]
fn paste_image_anchors_at_target_and_selects_it_on_its_page() {
    let mut a = app();
    a.create_note();
    let note = a.active;
    let page = a.page().id;
    let image = image::DynamicImage::new_rgba8(80, 60);
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    a.paste_image_at(bytes.get_ref(), "png", Point::new(420., 260.));
    a.add_page();
    wait(&mut a);
    let pasted = a.sessions[&note]
        .document
        .pages
        .iter()
        .find(|p| p.id == page)
        .unwrap();
    assert_eq!(pasted.objects.len(), 1);
    assert_eq!(
        pasted.ordered_objects().next().unwrap().bounds().min,
        Point::new(420., 260.)
    );
    assert!(a.page().objects.is_empty());
    // Leaving the page before the import finished does not select there.
    assert!(a.session().selection.is_empty());
    // Ctrl+V pastes at the pointer, ready to move or resize.
    a.tool = Tool::Pen;
    a.cursor = Some(Point::new(120., 90.));
    a.paste_image(bytes.get_ref(), "png");
    wait(&mut a);
    let id = *a.session().selection.iter().next().unwrap();
    assert_eq!(a.session().selection.len(), 1);
    assert_eq!(a.page().objects[&id].bounds().min, Point::new(120., 90.));
    assert_eq!(a.tool, Tool::Lasso);
    // Cropping keeps the kept part where it was at the same scale, crop
    // fractions refer to the whole image, and Reset crop restores it.
    let image_frame = |a: &Controller| match a.page().objects[&id].as_ref() {
        Object::Image(image) => (image.rect, image.crop),
        _ => panic!("the pasted object is an image"),
    };
    let (full, _) = image_frame(&a);
    let (w, h) = (full.width(), full.height());
    a.crop_selection(Some(Rect::new(0.25, 0.5, 0.5, 0.5)));
    assert_eq!(
        image_frame(&a),
        (
            Rect::new(120. + w / 4., 90. + h / 2., w / 2., h / 2.),
            Some(Rect::new(0.25, 0.5, 0.5, 0.5))
        )
    );
    a.crop_selection(Some(Rect::new(0., 0., 1., 0.5)));
    assert_eq!(image_frame(&a).0, Rect::new(120., 90., w, h / 2.));
    a.crop_selection(None);
    assert_eq!(image_frame(&a), (full, None));
    for _ in 0..3 {
        a.undo();
    }
    assert_eq!(image_frame(&a), (full, None));
    // Dragging inside the selection moves it and keeps the borrowed lasso; a
    // stroke started outside returns to the pen and inks from pen-down.
    a.session_mut().viewport.zoom = 2.;
    a.session_mut().viewport.pan = Point::new(30., -20.);
    let inside = a.page().objects[&id].bounds().center();
    drag(&mut a, inside, Point::new(10., 0.));
    assert_eq!(a.tool, Tool::Lasso);
    assert_eq!(a.session().selection, HashSet::from([id]));
    assert_eq!(a.page().objects[&id].bounds().min, Point::new(130., 90.));
    let start = Point::new(220., 160.);
    drag(&mut a, start, Point::new(30., 5.));
    assert_eq!(a.tool, Tool::Pen);
    assert!(a.session().selection.is_empty());
    let Object::Stroke(stroke) = a.page().ordered_objects().last().unwrap().as_ref() else {
        panic!("the outside press must ink, not select");
    };
    assert!(stroke.raw.first().unwrap().position().distance(start) < 0.01);
    a.undo();
    a.undo();
    a.undo();
    assert!(a.page().objects.is_empty());
    a.session_mut().viewport = Viewport::default();
    // Plain text pastes the same way at the hovering pen, and the selected
    // box moves with a mouse drag.
    a.set_tool(Tool::Pen);
    a.pointer(event(200., 150., Phase::Hover));
    a.paste_text_or_objects("Pasted text".into());
    let id = *a.session().selection.iter().next().unwrap();
    assert_eq!(a.session().selection.len(), 1);
    assert_eq!(a.page().objects[&id].bounds().min, a.cursor.unwrap());
    assert_eq!(a.tool, Tool::Lasso);
    let pasted = a.page().objects[&id].bounds().min;
    let mouse = |x, y, phase| PenEvent {
        device: Device::Mouse,
        ..event(x, y, phase)
    };
    a.pointer(mouse(210., 160., Phase::Down));
    a.pointer(mouse(250., 190., Phase::Move));
    a.pointer(mouse(250., 190., Phase::Up));
    let moved = a.page().objects[&id].bounds().min;
    assert!((moved.x - pasted.x - 40.).abs() < 0.01 && (moved.y - pasted.y - 30.).abs() < 0.01);
    a.undo();
    assert_eq!(a.page().objects[&id].bounds().min, pasted);
    a.undo();
    assert!(a.page().objects.is_empty());
    a.redo();
    assert_eq!(a.page().objects[&id].bounds().min, pasted);
    a.undo();
    assert!(a.page().objects.is_empty());
    // A pointer position scrolled out of view, as when the pointer left the
    // window, centers the image in the panned and zoomed view instead.
    let image = image::DynamicImage::new_rgba8(1000, 600);
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let paste = |a: &mut Controller, zoom: f32| {
        a.session_mut().viewport = Viewport {
            zoom,
            pan: Point::new(-300., -2000.),
            rotation: 0.,
        };
        a.cursor = Some(Point::new(120., 90.));
        a.paste_image(bytes.get_ref(), "png");
        wait(a);
        let id = *a.session().selection.iter().next().unwrap();
        a.page().objects[&id].bounds()
    };
    let bounds = paste(&mut a, 0.5);
    assert_eq!(bounds.min, Point::new(1150., 4450.));
    assert_eq!((bounds.width(), bounds.height()), (500., 300.));
    // Larger than the view, it keeps its top-left corner in sight.
    assert_eq!(paste(&mut a, 2.).min, Point::new(158., 1008.));
    a.undo();
    a.undo();
    assert!(a.page().objects.is_empty());
    a.redo();
    assert_eq!(a.page().objects.len(), 1);
    a.undo();
    assert!(a.page().objects.is_empty());
    a.session_mut().viewport.zoom = 2.;
    a.session_mut().viewport.pan = Point::new(30., -20.);
    // Pasted text borrows the lasso the same way and returns to the shape
    // tool it interrupted, including off the paper of an infinite page.
    a.session_mut().page_mut().properties.infinite = true;
    a.set_tool(Tool::Shape);
    a.paste_text_or_objects_at("Pasted".into(), Point::new(40., 40.));
    assert_eq!(a.tool, Tool::Lasso);
    drag(&mut a, Point::new(60., 60.), Point::new(20., 10.));
    assert_eq!(a.tool, Tool::Lasso);
    assert_eq!(a.page().objects.len(), 1);
    drag(&mut a, Point::new(-80., -60.), Point::new(40., 0.));
    assert_eq!(a.tool, Tool::Shape);
    assert!(a.session().selection.is_empty());
    assert!(
        a.page()
            .ordered_objects()
            .any(|o| matches!(o.as_ref(), Object::Shape(_)))
    );
}
/// A pen drag from document point `from` by `delta`.
fn drag(a: &mut Controller, from: Point, delta: Point) {
    for (i, phase) in [Phase::Down, Phase::Move, Phase::Move, Phase::Up]
        .into_iter()
        .enumerate()
    {
        let t = i as f32 / 3.;
        let p = Point::new(from.x + delta.x * t, from.y + delta.y * t);
        a.pointer(PenEvent {
            position: a.session().viewport.to_screen(p),
            timestamp: i as u64 * 12,
            ..event(0., 0., phase)
        });
    }
}
fn wait(a: &mut Controller) {
    let start = Instant::now();
    while a.has_background_work() {
        a.tick();
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(a.error.is_none(), "{:?}", a.error);
}
#[test]
fn save_with_autosave_off_removes_previously_saved_objects() {
    let mut a = app();
    draw(&mut a);
    a.flush().unwrap();
    a.settings.autosave = false;
    a.select_all();
    a.delete_selection();
    a.flush().unwrap();
    let d = Store::open(&a.database)
        .unwrap()
        .load(a.active)
        .unwrap()
        .unwrap();
    assert!(d.pages[0].objects.is_empty());
}
#[test]
fn long_active_stroke_recovers_and_cancel_removes_draft() {
    let mut a = app();
    a.pointer(event(20., 30., Phase::Down));
    a.pointer(event(22., 31., Phase::Move));
    a.last_draft = Instant::now() - Duration::from_secs(2);
    a.tick();
    a.persistence.flush().unwrap();
    let store = Store::open(&a.database).unwrap();
    let d = store.load(a.active).unwrap().unwrap();
    assert_eq!(d.pages[0].objects.len(), 1);
    a.cancel();
    a.persistence.flush().unwrap();
    assert!(
        store.load(a.active).unwrap().unwrap().pages[0]
            .objects
            .is_empty()
    );
}
#[test]
fn search_waits_for_new_text_to_be_durably_indexed() {
    let mut a = app();
    a.add_text("Freshly written heliotrope".into(), Point::new(10., 300.));
    a.add_text("An earlier heliotrope".into(), Point::new(10., 20.));
    a.search("heliotrope".into());
    wait(&mut a);
    assert_eq!(a.search_results.len(), 1);
    let parts = a.search_results[0].snippet_parts();
    assert!(parts.contains(&("heliotrope".to_string(), true)));
    assert!(
        a.search_results[0]
            .snippet_text()
            .contains("Freshly written heliotrope")
    );
    let page = a.page().id;
    a.search_focus = 1;
    let view = a.session().viewport.pan;
    a.navigate_search(a.active, page);
    // A match on the open page leaves the view where it is.
    assert_eq!(a.session().viewport.pan, view);
    // The find bar steps through matches in reading order, from the first.
    assert_eq!(a.search_highlights.len(), 2);
    assert!(a.search_highlights[0].min.y < a.search_highlights[1].min.y);
    assert_eq!(a.search_focus, 0);
}
#[test]
fn converted_shapes_keep_raw_sources_through_copy_and_undo() {
    let mut a = app();
    a.set_tool(Tool::Shape);
    draw(&mut a);
    assert_eq!(a.page().objects.len(), 2);
    let original = a
        .page()
        .objects
        .values()
        .find_map(|o| {
            if let Object::Stroke(s) = o.as_ref() {
                Some(s.raw.clone())
            } else {
                None
            }
        })
        .unwrap();
    a.select_all();
    assert_eq!(a.session().selection.len(), 1);
    let shape = *a.session().selection.iter().next().unwrap();
    // Unrelated objects keep this a sparse copy after its hidden source is
    // included, exercising the ranked path and the source's drawing order.
    for i in 0..8 {
        a.add_text(format!("Unrelated {i}"), Point::new(500., i as f32 * 50.));
    }
    a.session_mut().selection = HashSet::from([shape]);
    let copy = a.copy_objects();
    assert_eq!(
        copy.iter().map(Object::id).collect::<Vec<_>>(),
        a.page().order[..2]
    );
    a.paste_objects(copy);
    assert_eq!(a.page().objects.len(), 12);
    assert_eq!(a.page().hidden_sources().len(), 2);
    a.undo();
    assert_eq!(a.page().objects.len(), 10);
    let raw = a
        .page()
        .objects
        .values()
        .find_map(|o| {
            if let Object::Stroke(s) = o.as_ref() {
                Some(&s.raw)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(raw, &original);
}
#[test]
fn only_one_controller_can_write_a_data_directory() {
    let a = app();
    assert!(Controller::open(a.data_dir.clone()).is_err());
}
#[test]
fn enabling_autosave_catches_up_all_pending_edits() {
    let mut a = app();
    a.set_autosave(false);
    draw(&mut a);
    a.add_text("pending text".into(), Point::new(40., 50.));
    a.set_autosave(true);
    a.persistence.flush().unwrap();
    let d = Store::open(&a.database)
        .unwrap()
        .load(a.active)
        .unwrap()
        .unwrap();
    assert_eq!(d.pages[0].objects.len(), 2);
}
fn with_unloaded_note() -> (Controller, Id) {
    let mut a = app();
    a.create_note();
    a.create_note();
    a.rename("Other note".into());
    a.flush().unwrap();
    let path = a.data_dir.clone();
    drop(a);
    let a = Controller::open(path).unwrap();
    let id = a.notes.iter().find(|n| n.id != a.active).unwrap().id;
    (a, id)
}
#[test]
fn late_load_cannot_replace_a_new_note_or_overwrite_edits() {
    let (mut a, target) = with_unloaded_note();
    for _ in 0..3 {
        a.switch_note(target);
    }
    a.create_note();
    let created = a.active;
    a.add_text("Keep this edit".into(), Point::new(50., 50.));
    wait(&mut a);
    assert_eq!(a.active, created);
    assert_eq!(a.page().objects.len(), 1);
}
#[test]
fn input_during_a_tab_load_cannot_edit_either_document() {
    let (mut a, target) = with_unloaded_note();
    let original = a.active;
    a.switch_note(target);
    a.pointer(event(30., 40., Phase::Down));
    a.pointer(event(35., 43., Phase::Move));
    wait(&mut a);
    assert_eq!(a.active, target);
    assert!(a.page().objects.is_empty());
    assert!(a.sessions[&original].document.pages[0].objects.is_empty());
    assert!(!a.loading_note());
    a.pointer(event(30., 40., Phase::Down));
    a.pointer(event(35., 43., Phase::Up));
    assert_eq!(a.page().objects.len(), 1);
}
fn root() -> PathBuf {
    std::env::temp_dir().join(format!("folio-upgrade-{}", Id::new_v4()))
}
#[test]
fn undo_and_redo_survive_reopening_with_autosave_disabled() {
    let root = root();
    let mut a = Controller::open(root.clone()).unwrap();
    a.set_autosave(false);
    a.add_text("first".into(), Point::new(20., 20.));
    a.add_text("second".into(), Point::new(20., 60.));
    a.undo();
    a.flush().unwrap();
    drop(a);
    let mut a = Controller::open(root).unwrap();
    assert_eq!(a.page().objects.len(), 1);
    assert!(a.session().history.can_redo());
    a.redo();
    assert_eq!(a.page().objects.len(), 2);
    a.undo();
    a.undo();
    assert!(a.page().objects.is_empty());
}
#[test]
fn resize_and_rotation_handles_create_reversible_commands() {
    let mut a = app();
    let id = insert(&mut a, ink());
    a.set_tool(Tool::Rectangle);
    a.session_mut().selection.insert(id);
    let before = a.page().objects[&id].clone();
    let bounds = before.bounds();
    let event = |position: Point, phase| PenEvent {
        device: folio_input::Device::Tablet,
        tool: folio_input::Tool::Pen,
        phase,
        position: Point::new(position.x + 56., position.y + 36.),
        pressure: 0.7,
        tilt_x: 0.,
        tilt_y: 0.,
        buttons: 0,
        timestamp: 1000,
    };
    let start = Point::new(bounds.max.x, bounds.min.y);
    let end = Point::new(start.x + bounds.width(), start.y - 10.);
    a.pointer(event(start, Phase::Down));
    assert!(matches!(a.interaction, Some(Interaction::Resize { .. })));
    a.pointer(event(end, Phase::Move));
    a.pointer(event(end, Phase::Up));
    assert!(a.page().objects[&id].bounds().width() > bounds.width() * 1.9);
    a.undo();
    assert_eq!(a.page().objects[&id], before);
    a.session_mut().selection.insert(id);
    let handle = Point::new(bounds.center().x, bounds.min.y - 24.);
    let end = Point::new(bounds.center().x + 30., bounds.center().y);
    a.pointer(event(handle, Phase::Down));
    assert!(matches!(a.interaction, Some(Interaction::Rotate { .. })));
    a.pointer(event(end, Phase::Move));
    a.pointer(event(end, Phase::Up));
    assert!(a.page().objects[&id].bounds().height() > bounds.width() * 0.9);
    a.undo();
    assert_eq!(a.page().objects[&id], before);
    let Object::Stroke(original) = before.as_ref() else {
        unreachable!()
    };
    let Object::Stroke(restored) = a.page().objects[&id].as_ref() else {
        unreachable!()
    };
    assert!(Arc::ptr_eq(&restored.raw, &original.raw));
    assert!(Arc::ptr_eq(&restored.path, &original.path));

    // Image corners scale uniformly about the opposite corner for mouse and
    // pen, including drags past the minimum size.
    a.session_mut().selection.clear();
    let id = Id::new_v4();
    let page = a.page().id;
    let image = Arc::new(Object::Image(folio_document::ImageObject {
        id,
        asset: "missing.png".into(),
        rect: Rect::new(300., 300., 100., 50.),
        transform: Transform::default(),
        crop: None,
    }));
    a.commit(
        "Image",
        vec![Change::Object {
            page,
            id,
            before: None,
            after: Some(image.clone()),
            index: 1,
        }],
    );
    let bounds = image.bounds();
    let anchor = Point::new(bounds.min.x, bounds.max.y);
    let corner = Point::new(bounds.max.x, bounds.min.y);
    for (device, end) in [
        (folio_input::Device::Mouse, Point::new(corner.x + 100., corner.y)),
        (folio_input::Device::Tablet, Point::new(corner.x, corner.y + 30.)),
        (folio_input::Device::Mouse, Point::new(anchor.x - 80., anchor.y + 60.)),
    ] {
        a.session_mut().selection.insert(id);
        let event = |position, phase| PenEvent {
            device,
            ..event(position, phase)
        };
        a.pointer(event(corner, Phase::Down));
        a.pointer(event(end, Phase::Move));
        let live = a.interaction_transform();
        a.pointer(event(end, Phase::Up));
        let resized = a.page().objects[&id].bounds();
        assert!(live.apply(bounds.min).distance(resized.min) < 1e-3);
        assert!((resized.width() / resized.height() - 2.).abs() < 1e-3);
        assert!((resized.min.x - anchor.x).abs() < 1e-3);
        assert!((resized.max.y - anchor.y).abs() < 1e-3);
        assert!(resized.width() >= bounds.width() * 0.05 - 1e-3);
        assert_ne!(resized, bounds);
        a.undo();
        assert_eq!(a.page().objects[&id], image);
        a.redo();
        assert_eq!(a.page().objects[&id].bounds(), resized);
        a.undo();
    }
    // Image side handles stretch only their axis about the opposite side,
    // outward or inward, even when pressed off the handle's midpoint and
    // dragged with drift along the other axis.
    let center = bounds.center();
    for (side, delta, size) in [
        (Point::new(bounds.max.x, center.y), Point::new(60., 25.), (160., 50.)),
        (Point::new(center.x, bounds.max.y), Point::new(-30., 40.), (100., 90.)),
        (Point::new(bounds.min.x, center.y), Point::new(-50., -10.), (150., 50.)),
        (Point::new(center.x, bounds.min.y), Point::new(20., 30.), (100., 20.)),
    ] {
        a.session_mut().selection.insert(id);
        let off = if side.x == center.x {
            Point::new(4., 0.)
        } else {
            Point::new(0., -4.)
        };
        let press = Point::new(side.x + off.x, side.y + off.y);
        let end = Point::new(press.x + delta.x, press.y + delta.y);
        a.pointer(event(press, Phase::Down));
        assert!(matches!(
            a.interaction,
            Some(Interaction::Resize { uniform: false, .. })
        ));
        a.pointer(event(end, Phase::Move));
        a.pointer(event(end, Phase::Up));
        let resized = a.page().objects[&id].bounds();
        assert!((resized.width() - size.0).abs() < 1e-3, "{resized:?}");
        assert!((resized.height() - size.1).abs() < 1e-3, "{resized:?}");
        // The opposite side stays where it was.
        let opposite = Point::new(2. * center.x - side.x, 2. * center.y - side.y);
        assert!(
            (opposite.x - resized.min.x).abs() < 1e-3
                || (opposite.x - resized.max.x).abs() < 1e-3
                || opposite.x == center.x
        );
        assert!(
            (opposite.y - resized.min.y).abs() < 1e-3
                || (opposite.y - resized.max.y).abs() < 1e-3
                || opposite.y == center.y
        );
        a.undo();
        assert_eq!(a.page().objects[&id], image);
    }
}
fn ink() -> InkStroke {
    let mut b = StrokeBuilder::new(PenStyle::default());
    for i in 0..80 {
        b.push(StrokePoint::new(
            Point::new(100. + i as f32 * 2., 100.),
            0.2 + i as f32 * 0.008,
            i * 8,
        ));
    }
    b.finish().unwrap()
}
fn insert(a: &mut Controller, s: InkStroke) -> Id {
    let id = s.id;
    let page = a.page().id;
    a.commit(
        "Ink",
        vec![Change::Object {
            page,
            id,
            before: None,
            after: Some(Arc::new(Object::Stroke(s))),
            index: 0,
        }],
    );
    id
}
#[test]
fn undo_and_redo_survive_reopening() {
    let mut a = app();
    let root = a.data_dir.clone();
    a.add_text("Durable undo".into(), Point::new(100., 100.));
    a.undo();
    a.flush().unwrap();
    drop(a);
    let mut a = Controller::open(root.clone()).unwrap();
    assert!(a.session().history.can_redo());
    assert!(a.page().objects.is_empty());
    a.redo();
    assert_eq!(a.page().text(), "Durable undo");
    a.flush().unwrap();
    drop(a);
    let mut a = Controller::open(root.clone()).unwrap();
    assert!(a.session().history.can_undo());
    a.undo();
    assert!(a.page().objects.is_empty());
    drop(a);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn segment_erase_is_atomic_and_preserves_original_sensor_data() {
    let mut a = app();
    let root = a.data_dir.clone();
    let mut original = ink();
    let mut raw = original.raw.to_vec();
    raw[0].tilt_x = -0.0;
    raw[1].buttons = 5;
    original.raw = Arc::new(raw.into());
    insert(&mut a, original.clone());
    a.settings.segment_eraser = true;
    a.set_tool(Tool::Eraser);
    let event = |phase| PenEvent {
        device: folio_input::Device::Tablet,
        tool: folio_input::Tool::Eraser,
        phase,
        position: Point::new(231., 136.),
        pressure: 0.8,
        tilt_x: 0.,
        tilt_y: 0.,
        buttons: 0,
        timestamp: 1000,
    };
    a.pointer(event(Phase::Down));
    a.pointer(event(Phase::Up));
    assert_eq!(a.page().objects.len(), 2);
    for object in a.page().objects.values() {
        let Object::Stroke(s) = object.as_ref() else {
            panic!("Expected fragments")
        };
        assert_eq!(s.raw, original.raw);
        assert!(s.fragment_path.is_some());
    }
    a.flush().unwrap();
    let expected = a.session().document.clone();
    let expected_history = serde_json::to_value(&a.session().history).unwrap();
    drop(a);
    let mut a = Controller::open(root.clone()).unwrap();
    assert_eq!(a.session().document, expected);
    assert_eq!(
        serde_json::to_value(&a.session().history).unwrap(),
        expected_history
    );
    let first = a.page().objects.values().next().unwrap().clone();
    let Object::Stroke(first) = first.as_ref() else {
        panic!()
    };
    for object in a.page().objects.values() {
        let Object::Stroke(stroke) = object.as_ref() else {
            panic!()
        };
        assert!(Arc::ptr_eq(&first.raw, &stroke.raw));
        assert!(Arc::ptr_eq(&first.path, &stroke.path));
        assert_eq!(
            stroke.raw.first().unwrap().tilt_x.to_bits(),
            (-0.0_f32).to_bits()
        );
        assert_eq!(stroke.raw.get(1).unwrap().buttons, 5);
    }
    for (command, _) in a.session().history.entries() {
        for change in &command.changes {
            if let Change::Object { before, after, .. } = change {
                for object in before.iter().chain(after.iter()) {
                    if let Object::Stroke(stroke) = object.as_ref() {
                        assert!(Arc::ptr_eq(&first.raw, &stroke.raw));
                        assert!(Arc::ptr_eq(&first.path, &stroke.path));
                    }
                }
            }
        }
    }
    a.undo();
    assert_eq!(a.page().objects.len(), 1);
    assert_eq!(
        a.page().objects[&original.id].as_ref(),
        &Object::Stroke(original)
    );
    a.redo();
    assert_eq!(a.page().objects.len(), 2);
    drop(a);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn ink_erasers_protect_media_and_keep_their_own_radius() {
    let mut a = app();
    let original = ink();
    insert(&mut a, original);
    a.add_text("Protect me".into(), Point::new(150., 90.));
    let text = *a.session().selection.iter().next().unwrap();
    // A Smart Ink line crosses the eraser and hides the ink it was fitted
    // from; the eraser sits inside a rectangle, far from its outline.
    let mut source = StrokeBuilder::new(PenStyle::default());
    for i in 0..40 {
        source.push(StrokePoint::new(
            Point::new(175., 60. + i as f32 * 2.),
            0.5,
            i * 8,
        ));
    }
    let source = insert(&mut a, source.finish().unwrap());
    let shape = |kind, vertices, source_strokes| Shape {
        id: Id::new_v4(),
        kind,
        vertices,
        style: PenStyle::default(),
        transform: Transform::default(),
        source_strokes,
    };
    let line = shape(
        ShapeKind::Line,
        vec![Point::new(175., 60.), Point::new(175., 140.)],
        vec![source],
    );
    let corners = [
        (60., 40.),
        (290., 40.),
        (290., 160.),
        (60., 160.),
        (60., 40.),
    ];
    let rectangle = shape(
        ShapeKind::Rectangle,
        corners.map(|(x, y)| Point::new(x, y)).to_vec(),
        vec![],
    );
    let shapes = [line.clone(), rectangle.clone()];
    let (line, rectangle) = (line.id, rectangle.id);
    let page = a.page().id;
    let shapes = shapes
        .into_iter()
        .map(|s| Change::Object {
            page,
            id: s.id,
            before: None,
            after: Some(Arc::new(Object::Shape(s))),
            index: 0,
        })
        .collect();
    a.commit("Shapes", shapes);
    a.style.width = 80.;
    assert_eq!(a.settings.eraser_radius, 10.);
    a.set_tool(Tool::Eraser);
    let event = |phase| PenEvent {
        device: folio_input::Device::Tablet,
        tool: PenTool::Eraser,
        phase,
        position: Point::new(231., 136.),
        pressure: 0.8,
        tilt_x: 0.,
        tilt_y: 0.,
        buttons: 0,
        timestamp: 1000,
    };
    let before = a.page().objects.clone();
    for mode in [EraserMode::Stroke, EraserMode::Segment, EraserMode::Object] {
        a.settings.eraser_mode = mode;
        a.pointer(event(Phase::Down));
        a.pointer(event(Phase::Up));
        let objects = &a.page().objects;
        assert_eq!(objects.contains_key(&text), mode != EraserMode::Object);
        assert!(!objects.contains_key(&line) && !objects.contains_key(&source));
        assert!(objects.contains_key(&rectangle));
        a.undo();
        assert_eq!(a.page().objects, before);
        a.redo();
        assert!(!a.page().objects.contains_key(&line));
        a.undo();
    }
}
#[test]
fn refinement_applies_a_consistent_toggle_to_mixed_strokes_and_skips_media() {
    let mut a = app();
    let first = insert(&mut a, ink());
    let second = insert(&mut a, ink());
    a.session_mut().selection = HashSet::from([first]);
    a.refine_selection();
    a.session_mut().selection = HashSet::from([first, second]);
    a.refine_selection();
    assert!(
        a.page()
            .objects
            .values()
            .all(|o| matches!(o.as_ref(),Object::Stroke(s) if s.refinement_enabled))
    );
    a.refine_selection();
    assert!(
        a.page()
            .objects
            .values()
            .all(|o| matches!(o.as_ref(),Object::Stroke(s) if !s.refinement_enabled))
    );
    a.undo();
    assert!(
        a.page()
            .objects
            .values()
            .all(|o| matches!(o.as_ref(),Object::Stroke(s) if s.refinement_enabled))
    );
    a.add_text("Media".into(), Point::new(30., 30.));
    let before = a.session().document.clone();
    a.refine_selection();
    assert_eq!(a.session().document, before);
}
