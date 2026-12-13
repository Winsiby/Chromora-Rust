use super::*;
use crate::core::{self, SkinRegion};
use image::{Rgb, RgbImage};
use tempfile::tempdir;

fn image(w: u32, h: u32, seed: u32) -> PhotoDocument {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("fixture.png");
    RgbImage::from_fn(w, h, |x, y| {
        let n = ((x + seed) * 11 + (y + seed) * 5 + 37 * (x / 12) + 41 * (y / 8)) % 142;
        Rgb([
            (n + 38) as u8,
            (n * 3 / 4 + 30 + x % 24) as u8,
            (n / 2 + 36 + y % 50) as u8,
        ])
    })
    .save(&path)
    .unwrap();
    core::open_image(&path).unwrap()
}
fn options(mode: MatchMode) -> MatchOptions {
    MatchOptions {
        mode,
        ..Default::default()
    }
}

#[test]
fn lab_and_ciede_reference_pairs() {
    let white = metrics::lab([1.; 3]);
    assert!((white[0] - 100.).abs() < 0.001 && white[1].abs() < 0.001 && white[2].abs() < 0.001);
    assert!(metrics::lab([0.; 3]).iter().all(|v| v.abs() < 0.001));
    for (x, y, expected) in [
        ([50., 2.6772, -79.7751], [50., 0., -82.7485], 2.0425),
        ([50., 3.1571, -77.2803], [50., 0., -82.7485], 2.8615),
        ([50., 0., 0.], [50., -1., 2.], 2.3669),
        ([50., 2.49, -0.001], [50., -2.49, 0.0011], 7.2195),
        (
            [60.2574, -34.0099, 36.2677],
            [60.4626, -34.1751, 39.4387],
            1.2644,
        ),
    ] {
        assert!(
            (metrics::delta_e00(x, y) - expected).abs() < 0.00015,
            "{:?} {:?}",
            x,
            y
        );
        assert!((metrics::delta_e00(y, x) - expected).abs() < 0.00015);
        assert!(metrics::delta_e00(x, x) < 1e-5);
    }
}

#[test]
fn explicit_copy_handles_locks_absent_fields_and_unknown_keys() {
    let mut target = image(40, 30, 0);
    core::set_exposure(&mut target, 0.5).unwrap();
    target.settings.contrast = 31.;
    target.settings.geometry.quarter_turns = 2;
    let mut o = options(MatchMode::Copy);
    o.fields = vec![
        "blueSat".into(),
        "exposure".into(),
        "contrast".into(),
        "curves".into(),
    ];
    o.locked = vec!["exposure".into()];
    let src = json!({"exposure":1.0,"blueSat":-8,"curves":{"rgb":[[0,0],[1,0.8]]},"sharpening":63});
    let result = copy_reference(&target, &src, &o).unwrap();
    assert_eq!(result.diagnostics["missing"], json!(["contrast"]));
    assert_eq!(result.diagnostics["locked"], json!(["exposure"]));
    assert_eq!(result.settings.blue_sat, -8.);
    assert_eq!(result.settings.curves["rgb"][1][1], 0.8);
    assert_eq!(result.settings.contrast, 31.);
    assert_eq!(result.settings.exposure, 0.5);
    assert_eq!(result.settings.geometry, target.settings.geometry);
    assert_eq!(result.settings.sharpening, 0.);
    assert!(copy_reference(&target, &json!({"blueSat":1,"bad":1}), &o).is_err());
    assert!(copy_reference(&target, &json!({"exposure":0.03}), &o).is_err());
    o.strength = 0.8;
    assert!(copy_reference(&target, &src, &o).is_err());
}

#[test]
fn project_copy_never_opens_untrusted_asset_paths_or_picks_an_ambiguous_photo() {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("ref.chromora");
    let photo = |v| {
        json!({"settings":{"blueSat":v},"source_path":"never/read/this",
        "lut_path":"private/not-an-input.cube","lut_sha256":"a".repeat(64),
        "color_pipeline":"legacy_srgb"})
    };
    std::fs::write(
        &file,
        json!({"schema_version":7,"render_version":"chromora-0.8-srgb-v4",
        "photos":[photo(-8),photo(-19)]})
        .to_string(),
    )
    .unwrap();
    assert!(load_copy_source(&file, None).is_err());
    assert!(load_copy_source(&file, Some("p_3")).is_err());
    let source = load_copy_source(&file, Some("p_2")).unwrap();
    assert!(!source.to_string().contains("private"));
    let r = copy_reference(&image(16, 16, 2), &source, &options(MatchMode::Copy)).unwrap();
    assert_eq!(r.settings.blue_sat, -19.);
    assert_eq!(r.diagnostics["warnings"].as_array().unwrap().len(), 2);
    std::fs::write(
        &file,
        json!({"chromoraPreset":1,"group":"landscape","values":{"blueSat":1}}).to_string(),
    )
    .unwrap();
    assert_eq!(load_copy_source(&file, None).unwrap(), json!({"blueSat":1}));
}

#[test]
fn native_strength_quantizes_exposure_and_resamples_legal_curves() {
    let mut base = AdjustmentSettings {
        shadow_hue: 350.,
        blue_sat: -15.,
        ..Default::default()
    };
    let mut full = AdjustmentSettings {
        shadow_hue: 10.,
        exposure: 0.35,
        blue_sat: 21.,
        ..Default::default()
    };
    base.curves.insert(
        "rgb".into(),
        (0..=11)
            .map(|i| {
                let x = i as f32 / 11.;
                [x, x * x]
            })
            .collect(),
    );
    full.curves.insert(
        "rgb".into(),
        (0..=10)
            .map(|i| {
                let x = i as f32 / 10.;
                [x, x.sqrt()]
            })
            .collect(),
    );
    full.geometry.quarter_turns = 1;
    let locked = vec!["blueSat".into()];
    let s = blend_settings(&base, &full, 0.5, &locked).unwrap();
    assert_eq!(s.shadow_hue, 0.);
    assert_eq!(s.blue_sat, -15.);
    assert_eq!(s.geometry, base.geometry);
    assert_eq!(s.curves["rgb"].len(), 12);
    check_settings(&s).unwrap();
    assert_eq!(blend_settings(&base, &full, 0., &locked).unwrap(), base);
    assert!(blend_settings(&base, &full, 0.5, &["bad".into()]).is_err());
    assert!(blend_settings(&base, &full, f32::NAN, &[]).is_err());
    assert_eq!(
        blend_settings(&base, &full, 1., &[]).unwrap().curves,
        full.curves
    );
}

#[test]
fn paired_lossless_export_reduces_held_out_delta_and_preserves_original() {
    let target = image(96, 80, 0);
    let mut edited = target.clone();
    edited.settings.temperature = 14.;
    edited.settings.saturation = -20.;
    core::set_exposure(&mut edited, 0.45).unwrap();
    let tmp = tempdir().unwrap();
    let reference_file = tmp.path().join("grade.png");
    core::render_preview(&edited)
        .unwrap()
        .save(&reference_file)
        .unwrap();
    let reference = core::open_image(&reference_file).unwrap();
    let r = match_reference(
        &target,
        &reference,
        &options(MatchMode::Auto),
        &RenderCancellation::new(),
    )
    .unwrap();
    assert_eq!(r.mode, MatchMode::Paired);
    for key in ["median", "p95"] {
        assert!(
            r.diagnostics["delta_e00_after"][key].as_f64().unwrap()
                < r.diagnostics["delta_e00_before"][key].as_f64().unwrap(),
            "{:?}",
            r.diagnostics
        );
    }
    assert!(r.diagnostics["validation_coverage"].as_f64().unwrap() > 0.);
    assert_eq!(target.settings, Default::default());
    let identical = match_reference(
        &target,
        &target,
        &options(MatchMode::Paired),
        &RenderCancellation::new(),
    )
    .unwrap();
    assert_eq!(identical.settings, target.settings);
}

#[test]
fn registered_quarter_turn_and_crop_do_not_change_target_geometry() {
    let target = image(100, 80, 2);
    let mut edited = target.clone();
    edited.settings.geometry.quarter_turns = 1;
    edited.settings.geometry.crop = Some(core::NormalizedRect {
        x: 0.1,
        y: 0.1,
        width: 0.8,
        height: 0.8,
    });
    core::set_exposure(&mut edited, 0.3).unwrap();
    let result = match_reference(
        &target,
        &edited,
        &options(MatchMode::Paired),
        &RenderCancellation::new(),
    )
    .unwrap();
    assert_eq!(result.settings.geometry, target.settings.geometry);
    assert!(result.settings.exposure > 0.);
}

#[test]
fn style_avoids_unshared_hues_and_no_fake_pair_score() {
    let mut target = image(60, 50, 41);
    core::set_exposure(&mut target, 0.3).unwrap();
    target.settings.blue_sat = -15.;
    target.settings.skin_region = Some(SkinRegion {
        x: 0.15,
        y: 0.2,
        width: 0.2,
        height: 0.25,
    });
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("unrelated.png");
    RgbImage::from_fn(60, 50, |x, y| {
        Rgb([42 + (y / 2) as u8, 110 + x as u8, 88 + (x + y) as u8])
    })
    .save(&path)
    .unwrap();
    let reference = core::open_image(&path).unwrap();
    let o = MatchOptions {
        strength: 0.7,
        protect_skin: true,
        locked: vec!["exposure".into()],
        ..Default::default()
    };
    let r = match_reference(&target, &reference, &o, &RenderCancellation::new()).unwrap();
    assert_eq!(r.mode, MatchMode::Style);
    assert_eq!(r.settings.exposure, 0.3);
    assert_eq!(r.settings.blue_sat, -15.);
    assert!(r.diagnostics.get("delta_e00_after").is_none());
    assert!(r.diagnostics["protected_region_delta_e00"].is_number());
    let paired = match_reference(
        &target,
        &reference,
        &options(MatchMode::Paired),
        &RenderCancellation::new(),
    );
    assert!(paired.is_err());
    let cancel = RenderCancellation::new();
    cancel.cancel();
    assert!(matches!(
        match_reference(&target, &reference, &o, &cancel),
        Err(CoreError::Cancelled)
    ));
}

#[test]
fn style_transfers_color_and_saved_results_do_not_depend_on_the_reference() {
    let tmp = tempdir().unwrap();
    let source = tmp.path().join("original.png");
    let reference_path = tmp.path().join("reference.png");
    let project = tmp.path().join("edit.chromora");
    RgbImage::from_fn(48, 40, |x, y| {
        Rgb([65 + (x + y) as u8, 95 + y as u8, 110 + x as u8])
    })
    .save(&source)
    .unwrap();
    RgbImage::from_fn(64, 50, |x, y| {
        Rgb([123 + y as u8, 110 + x as u8, 92 + (x + y) as u8])
    })
    .save(&reference_path)
    .unwrap();
    let mut target = core::open_image(&source).unwrap();
    let reference = core::open_image(&reference_path).unwrap();
    let mut o = options(MatchMode::Style);
    o.locked = vec!["exposure".into()];
    let r = match_reference(&target, &reference, &o, &RenderCancellation::new()).unwrap();
    assert_ne!(r.settings, target.settings);
    core::set_settings(&mut target, r.settings).unwrap();
    core::save_project(&target, &project).unwrap();
    std::fs::remove_file(reference_path).unwrap();
    let reopened = core::load_project(&project).unwrap();
    assert_eq!(reopened.settings, target.settings);
    assert_eq!(
        core::render_preview(&reopened).unwrap(),
        core::render_preview(&target).unwrap()
    );
    assert!(reopened.lut.is_none());
}
