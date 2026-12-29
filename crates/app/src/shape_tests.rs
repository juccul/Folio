use super::*;
use crate::interaction::INK_HOLD_DELAY;
use folio_input::Device;
use std::f32::consts::TAU;

fn event(app: &Controller, p: Point, phase: Phase) -> PenEvent {
    PenEvent {
        device: Device::Tablet,
        tool: PenTool::Pen,
        phase,
        position: app.session().viewport.to_screen(p),
        pressure: 0.7,
        tilt_x: 12.,
        tilt_y: -8.,
        buttons: 0,
        timestamp: 100,
    }
}
fn begin(app: &mut Controller, vertices: &[Point]) {
    begin_with_device(app, vertices, Device::Tablet);
}
fn begin_with_device(app: &mut Controller, vertices: &[Point], device: Device) {
    let mut first = true;
    for pair in vertices.windows(2) {
        for i in 0..=12 {
            let p = pair[0].lerp(pair[1], i as f32 / 12.);
            let mut input = event(
                app,
                p,
                if first {
                    first = false;
                    Phase::Down
                } else {
                    Phase::Move
                },
            );
            input.device = device;
            app.pointer(input);
        }
    }
}
fn hold(app: &mut Controller) {
    let Some(Interaction::Ink { last_move, .. }) = &mut app.interaction else {
        panic!("No active ink");
    };
    *last_move = Instant::now() - Duration::from_millis(650);
}
fn finish(app: &mut Controller, p: Point) {
    app.pointer(event(app, p, Phase::Up));
}
fn with_app(test: impl FnOnce(&mut Controller)) {
    let root = std::env::temp_dir().join(format!("folio-shape-test-{}", Id::new_v4()));
    let mut app = Controller::open(root.clone()).unwrap();
    test(&mut app);
    app.flush().unwrap();
    drop(app);
    std::fs::remove_dir_all(root).unwrap();
}
fn shapes(app: &Controller) -> Vec<&Shape> {
    app.page()
        .objects
        .values()
        .filter_map(|o| {
            if let Object::Shape(s) = o.as_ref() {
                Some(s)
            } else {
                None
            }
        })
        .collect()
}
#[test]
fn pen_hold_survives_endpoint_tremor_at_different_zoom_levels() {
    with_app(|app| {
        for zoom in [0.5, 1., 4.] {
            app.session_mut().viewport.zoom = zoom;
            let end = Point::new(180., 180.);
            begin(app, &[Point::new(60., 60.), end]);
            hold(app);
            for delta in [
                Point::new(1.5, 1.),
                Point::new(-1., 1.5),
                Point::new(1., -1.),
            ] {
                app.pointer(event(
                    app,
                    Point::new(end.x + delta.x / zoom, end.y + delta.y / zoom),
                    Phase::Move,
                ));
            }
            app.tick();
            assert!(
                matches!(&app.interaction,Some(Interaction::Ink{preview:Some(fit),..}) if fit.kind==ShapeKind::Line)
            );
            finish(app, end);
            assert_eq!(shapes(app).last().unwrap().kind, ShapeKind::Line);
        }
    });
}
#[test]
fn recognized_shape_survives_small_moves_and_release_without_refitting() {
    for device in [Device::Mouse, Device::Tablet] {
        for zoom in [0.25, 0.5, 1., 4.] {
            for vertices in [
                vec![Point::new(60., 60.), Point::new(180., 180.)],
                vec![
                    Point::new(100., 100.),
                    Point::new(200., 100.),
                    Point::new(200., 180.),
                    Point::new(100., 180.),
                    Point::new(100., 100.),
                ],
            ] {
                with_app(|app| {
                    app.session_mut().viewport.zoom = zoom;
                    begin_with_device(app, &vertices, device);
                    hold(app);
                    // Recognition must latch the actual endpoint, including the
                    // small movement tolerated while waiting for the hold.
                    let end = *vertices.last().unwrap();
                    let anchor = Point::new(end.x + 3. / zoom, end.y);
                    let mut input = event(app, anchor, Phase::Move);
                    input.device = device;
                    app.pointer(input);
                    app.tick();
                    let Some(Interaction::Ink {
                        preview: Some(fitted),
                        ..
                    }) = &app.interaction
                    else {
                        panic!("Expected recognized shape");
                    };
                    let fitted = fitted.clone();
                    // Repeated motion travels far in total but remains within
                    // the fixed endpoint tolerance. It must not change geometry.
                    for delta in [15., -10., 8., -12.].into_iter().cycle().take(64) {
                        let p = Point::new(anchor.x + delta / zoom, anchor.y);
                        let mut input = event(app, p, Phase::Move);
                        input.device = device;
                        app.pointer(input);
                        app.tick();
                        assert!(matches!(
                            &app.interaction,
                            Some(Interaction::Ink { preview: Some(fit), .. })
                                if fit.kind == fitted.kind && fit.vertices == fitted.vertices
                        ));
                    }
                    let p = Point::new(anchor.x, anchor.y + 12. / zoom);
                    let mut input = event(app, p, Phase::Up);
                    input.device = device;
                    app.pointer(input);
                    assert_eq!(shapes(app).len(), 1);
                    assert_eq!(shapes(app)[0].kind, fitted.kind);
                    assert_eq!(shapes(app)[0].vertices, fitted.vertices);
                });
            }
        }
    }
}

#[test]
fn recognized_shape_returns_to_ink_on_large_motion_including_pen_up() {
    for zoom in [0.25, 0.5, 1., 4.] {
        for phase in [Phase::Move, Phase::Up] {
            with_app(|app| {
                app.session_mut().viewport.zoom = zoom;
                let end = Point::new(180., 180.);
                begin(app, &[Point::new(60., 60.), end]);
                hold(app);
                app.tick();
                assert!(matches!(
                    &app.interaction,
                    Some(Interaction::Ink {
                        preview: Some(_),
                        ..
                    })
                ));
                if phase == Phase::Move {
                    // Slow travel still cancels: do not move the anchor with
                    // each small input event once recognition has latched.
                    for delta in 1..=16 {
                        let p = Point::new(end.x + delta as f32 / zoom, end.y);
                        app.pointer(event(app, p, Phase::Move));
                        assert!(matches!(
                            &app.interaction,
                            Some(Interaction::Ink {
                                preview: Some(_),
                                ..
                            })
                        ));
                    }
                }
                let p = Point::new(end.x + 20. / zoom, end.y);
                app.pointer(event(app, p, phase));
                if phase == Phase::Move {
                    assert!(matches!(
                        &app.interaction,
                        Some(Interaction::Ink {
                            preview: None,
                            fit_attempted: false,
                            last_move,
                            ..
                        }) if last_move.elapsed() < INK_HOLD_DELAY
                    ));
                    finish(app, p);
                }
                assert!(shapes(app).is_empty());
                assert!(
                    app.page()
                        .objects
                        .values()
                        .any(|o| matches!(o.as_ref(), Object::Stroke(_)))
                );
            });
        }
    }
}

#[test]
fn pen_up_checks_a_hold_even_when_preview_tick_was_missed() {
    with_app(|app| {
        let vertices = [
            Point::new(241., 428.),
            Point::new(250., 389.),
            Point::new(254., 362.),
            Point::new(279., 396.),
            Point::new(307., 425.),
            Point::new(235., 427.),
        ];
        begin(app, &vertices);
        hold(app);
        finish(app, *vertices.last().unwrap());
        assert_eq!(shapes(app)[0].kind, ShapeKind::Triangle);
        let source = shapes(app)[0].source_strokes[0];
        let original = app.page().objects[&source].clone();
        assert!(
            matches!(original.as_ref(),Object::Stroke(s) if s.raw.first().is_some_and(|p| p.pressure==0.7&&p.tilt_x==12.))
        );
        app.undo();
        assert!(app.page().objects.is_empty());
        app.redo();
        assert_eq!(app.page().objects[&source], original);
    });
}
#[test]
fn ordinary_pen_unheld_or_disabled_and_held_highlighter_stay_ink() {
    with_app(|app| {
        let vertices = [Point::new(100., 100.), Point::new(200., 200.)];
        begin(app, &vertices);
        finish(app, vertices[1]);
        assert!(shapes(app).is_empty());
        app.settings.hold_shapes = false;
        begin(app, &vertices);
        hold(app);
        app.tick();
        finish(app, vertices[1]);
        assert!(shapes(app).is_empty());
        app.settings.hold_shapes = true;
        app.style.tool = InkTool::Highlighter;
        begin(app, &vertices);
        hold(app);
        app.tick();
        finish(app, vertices[1]);
        assert!(shapes(app).is_empty());
    });
}
#[test]
fn explicit_shape_tool_still_snaps_on_lift_without_a_hold() {
    with_app(|app| {
        app.set_tool(Tool::Shape);
        app.settings.hold_shapes = false;
        let vertices = [
            Point::new(344., 23.),
            Point::new(347., 51.),
            Point::new(344., 111.),
            Point::new(381., 97.),
            Point::new(415., 99.),
        ];
        begin(app, &vertices);
        finish(app, *vertices.last().unwrap());
        assert_eq!(shapes(app)[0].kind, ShapeKind::Polyline);
        assert_eq!(shapes(app)[0].vertices.len(), 3);
        let v = &shapes(app)[0].vertices;
        let dot = (v[1].x - v[0].x) * (v[2].x - v[1].x) + (v[1].y - v[0].y) * (v[2].y - v[1].y);
        assert!(dot.abs() < 0.01);
    });
}
#[test]
fn held_multi_stroke_arrows_keep_all_sources_and_undo_restores_the_lines() {
    let tail = Point::new(452., 301.);
    let tip = Point::new(517., 203.);
    let left = Point::new(480., 214.);
    let right = Point::new(532., 257.);
    let near_tip = Point::new(512., 210.);
    for traces in [
        vec![vec![tail, tip], vec![left, tip, right]],
        vec![vec![left, tip, right], vec![tip, tail]],
        vec![vec![tail, tip], vec![left, tip], vec![right, tip]],
        vec![vec![tip, right], vec![tip, left], vec![tail, near_tip]],
    ] {
        with_app(|app| {
            let (last, earlier) = traces.split_last().unwrap();
            for trace in earlier {
                begin(app, trace);
                hold(app);
                finish(app, *trace.last().unwrap());
            }
            let original = app.page().objects.clone();
            assert!(shapes(app).iter().all(|s| s.kind != ShapeKind::Arrow));
            begin(app, last);
            hold(app);
            app.tick();
            finish(app, *last.last().unwrap());
            assert_eq!(shapes(app).len(), 1, "{traces:?}");
            let arrow = shapes(app)[0];
            assert_eq!(arrow.kind, ShapeKind::Arrow);
            assert_eq!(arrow.source_strokes.len(), traces.len());
            for id in &arrow.source_strokes {
                assert!(matches!(app.page().objects[id].as_ref(), Object::Stroke(_)));
            }
            app.undo();
            assert_eq!(app.page().objects, original);
            app.redo();
            assert_eq!(shapes(app)[0].kind, ShapeKind::Arrow);
            app.flush().unwrap();
            let store = Store::open(&app.database).unwrap();
            let restored = store.load(app.active).unwrap().unwrap();
            assert!(restored.pages[0].objects.values().any(|o|matches!(o.as_ref(),Object::Shape(s) if s.kind==ShapeKind::Arrow&&s.source_strokes.len()==traces.len())));
        });
    }
}
#[test]
fn held_arc_serializes_and_reloads_as_an_open_shape_with_original_ink() {
    with_app(|app| {
        let arc = (0..=32)
            .map(|i| {
                let a = i as f32 / 32. * TAU * 0.64;
                Point::new(150. + 50. * a.cos(), 150. + 50. * a.sin())
            })
            .collect::<Vec<_>>();
        begin(app, &arc);
        hold(app);
        app.tick();
        finish(app, *arc.last().unwrap());
        let fitted = shapes(app)[0];
        assert_eq!(fitted.kind, ShapeKind::Arc);
        assert!(fitted.vertices[0].distance(*fitted.vertices.last().unwrap()) > 20.);
        app.flush().unwrap();
        let store = Store::open(&app.database).unwrap();
        let restored = store.load(app.active).unwrap().unwrap();
        assert_eq!(restored.pages[0].objects, app.page().objects);
    });
}
#[test]
fn arrow_join_requires_a_recent_matching_trace_and_shape_intent() {
    for case in ["old", "different_preset", "no_hold", "unrelated"] {
        with_app(|app| {
            let shaft = [Point::new(452., 301.), Point::new(517., 203.)];
            begin(app, &shaft);
            hold(app);
            finish(app, shaft[1]);
            let line = shapes(app)[0].id;
            if case == "old" {
                let source = shapes(app)[0].source_strokes[0];
                let mut original = app.page().objects[&source].as_ref().clone();
                if let Object::Stroke(s) = &mut original {
                    s.created_at -= 6000;
                }
                let page = app.session().page;
                app.session_mut().document.pages[page]
                    .objects
                    .insert(source, Arc::new(original));
            } else if case == "different_preset" {
                app.style.width *= 2.;
            }
            let mut head = vec![
                Point::new(480., 214.),
                Point::new(517., 203.),
                Point::new(532., 257.),
            ];
            if case == "unrelated" {
                // One barb plus nearby unrelated ink is not a two-sided head.
                let other = [Point::new(540., 190.), Point::new(560., 250.)];
                begin(app, &other);
                finish(app, other[1]);
                head.pop();
            }
            begin(app, &head);
            if case != "no_hold" {
                hold(app);
            }
            finish(app, *head.last().unwrap());
            assert!(app.page().objects.contains_key(&line));
            assert!(shapes(app).iter().all(|s| s.kind != ShapeKind::Arrow));
        });
    }
}

#[test]
fn failed_hold_is_not_retried_until_pen_moves() {
    with_app(|app| {
        app.pointer(event(app, Point::new(40., 40.), Phase::Down));
        hold(app);
        app.tick();
        assert!(matches!(
            &app.interaction,
            Some(Interaction::Ink {
                fit_attempted: true,
                preview: None,
                ..
            })
        ));
        // A stationary failed fit must stay quiescent on subsequent UI ticks.
        for _ in 0..8 {
            app.tick();
        }
        app.pointer(event(app, Point::new(100., 40.), Phase::Move));
        assert!(matches!(
            &app.interaction,
            Some(Interaction::Ink {
                fit_attempted: false,
                ..
            })
        ));
        for x in 101..180 {
            app.pointer(event(app, Point::new(x as f32, 40.), Phase::Move));
        }
        hold(app);
        app.tick();
        assert!(
            matches!(&app.interaction, Some(Interaction::Ink { preview: Some(fit), .. }) if fit.kind == ShapeKind::Line)
        );
        finish(app, Point::new(180., 40.));
    });
}
#[test]
fn menu_shapes_are_placed_by_dragging_and_undo_in_one_step() {
    with_app(|app| {
        let drag = |app: &mut Controller, from: Point, to: Point| {
            app.pointer(event(app, from, Phase::Down));
            app.pointer(event(app, from.lerp(to, 0.5), Phase::Move));
            app.pointer(event(app, to, Phase::Move));
            finish(app, to);
        };
        let (from, to) = (Point::new(300., 200.), Point::new(180., 260.));
        for (count, kind) in [
            ShapeKind::Line,
            ShapeKind::Arrow,
            ShapeKind::Rectangle,
            ShapeKind::Square,
            ShapeKind::Circle,
            ShapeKind::Ellipse,
            ShapeKind::Triangle,
            ShapeKind::Diamond,
        ]
        .into_iter()
        .enumerate()
        {
            app.choose_shape(kind);
            assert_eq!(shapes(app).len(), count, "choosing adds nothing");
            // A tap places nothing.
            drag(app, from, from);
            assert_eq!(shapes(app).len(), count);
            drag(app, from, to);
            assert_eq!(shapes(app).len(), count + 1);
            // The placed shape is selected, ready to adjust.
            let shape = *shapes(app).iter().find(|s| s.kind == kind).unwrap();
            assert_eq!(app.tool, Tool::Lasso);
            assert_eq!(app.session().selection, HashSet::from([shape.id]));
            let r = Rect::from_points(shape.vertices.iter().copied());
            let near = |a: f32, b: f32| (a - b).abs() < 0.1;
            match kind {
                // Drawn from the press to the release.
                ShapeKind::Line | ShapeKind::Arrow => {
                    assert!(shape.vertices[0].distance(from) < 0.1);
                    assert!(shape.vertices[1].distance(to) < 0.1);
                }
                ShapeKind::Square | ShapeKind::Circle => {
                    assert!(near(r.width(), 120.) && near(r.height(), 120.));
                    assert!(near(r.max.x, 300.) && near(r.min.y, 200.));
                }
                _ => assert!(r.min.distance(Point::new(180., 200.)) < 0.1
                    && r.max.distance(Point::new(300., 260.)) < 0.1),
            }
        }
        // Even sides give way to the page edge.
        app.choose_shape(ShapeKind::Square);
        drag(app, Point::new(200., 30.), Point::new(100., 10.));
        app.session().document.validate().unwrap();
        let page = &app.page().properties;
        let page = Rect::new(0., 0., page.width, page.height);
        assert_eq!(shapes(app).len(), 9);
        assert!(shapes(app).iter().flat_map(|s| &s.vertices).all(|p| page.contains(*p)));
        app.undo();
        assert_eq!(shapes(app).len(), 8);
        // Dragging the placed shape moves it; pressing away from it returns
        // to placing the same kind.
        app.choose_shape(ShapeKind::Diamond);
        drag(app, Point::new(400., 400.), Point::new(500., 500.));
        drag(app, Point::new(450., 450.), Point::new(470., 450.));
        assert_eq!(shapes(app).len(), 9);
        drag(app, Point::new(100., 600.), Point::new(100., 600.));
        assert_eq!((app.tool, app.shape_kind), (Tool::Shape, Some(ShapeKind::Diamond)));
        assert!(app.session().selection.is_empty());
        drag(app, Point::new(100., 600.), Point::new(200., 700.));
        assert_eq!(shapes(app).len(), 10);
        // Choosing the tool itself returns to freehand drawing.
        app.set_tool(Tool::Shape);
        assert_eq!(app.shape_kind, None);
    });
}
