//! Separate offline reference-match contract. It never attaches to a live window.
use super::*;
use chromora::core::reference_match::{self, MatchMode, MatchOptions};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchRequest {
    source: PathBuf,
    reference: PathBuf,
    output_dir: PathBuf,
    #[serde(default)]
    mode: MatchMode,
    strength: Option<f32>,
    #[serde(default)]
    locked: Vec<String>,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(default)]
    protect_skin: bool,
    source_photo_id: Option<String>,
    #[serde(default)]
    adjustments: Map<String, Value>,
    #[serde(default = "default_preview_edge")]
    preview_long_edge: u32,
}

pub(super) fn run(path: &Path) -> Result<Value> {
    let path = path.canonicalize()?;
    let request: MatchRequest = serde_json::from_slice(&read_request(&path)?)?;
    if !(1..=3000).contains(&request.preview_long_edge) {
        return Err("preview_long_edge must be in 1..=3000".into());
    }
    if request.mode != MatchMode::Copy && request.source_photo_id.is_some() {
        return Err("source_photo_id requires copy mode".into());
    }
    let options = MatchOptions {
        mode: request.mode,
        strength: request.strength.unwrap_or(1.),
        locked: request.locked,
        fields: request.fields,
        protect_skin: request.protect_skin,
    };
    options.validate()?;
    let base = path.parent().ok_or("request has no parent directory")?;
    let source = resolve(base, &request.source).canonicalize()?;
    let reference = resolve(base, &request.reference).canonicalize()?;
    let requested = resolve(base, &request.output_dir);
    if requested.try_exists()? {
        return Err("output_dir already exists; previous results are preserved".into());
    }
    let parent = requested
        .parent()
        .ok_or("output_dir has no parent")?
        .canonicalize()?;
    let output = parent.join(
        requested
            .file_name()
            .ok_or("output_dir must name a new directory")?,
    );
    let mut target = core::open_image(&source)?;
    let settings = apply_adjustments(&target.settings, &request.adjustments)?;
    core::set_settings(&mut target, settings)?;
    core::prepare_preview(&mut target)?;
    let result = if options.mode == MatchMode::Copy {
        let values =
            reference_match::load_copy_source(&reference, request.source_photo_id.as_deref())?;
        reference_match::copy_reference(&target, &values, &options)?
    } else {
        let reference = core::open_image(&reference)?;
        reference_match::match_reference(&target, &reference, &options, &RenderCancellation::new())?
    };
    core::set_settings(&mut target, result.settings)?;
    let preview = core::render_preview_at(&target, Some(request.preview_long_edge))?;
    if digest(&source)? != target.source_sha256 {
        return Err("source changed during matching".into());
    }
    // Reserve a fresh directory atomically. Do not export the reference, its
    // path or any derived LUT into the saved native document.
    fs::create_dir(&output)?;
    let preview_path = output.join("preview.png");
    let project_path = output.join("edit.chromora");
    let response_path = output.join("response.json");
    let mut writer = BufWriter::new(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&preview_path)?,
    );
    preview.write_to(&mut writer, image::ImageFormat::Png)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    core::save_workspace(
        &WorkspaceDocument {
            name: "Reference match".into(),
            photos: vec![target.clone()],
            current_index: 0,
        },
        &project_path,
    )?;
    if digest(&source)? != target.source_sha256 {
        return Err("source changed during processing; do not accept these outputs".into());
    }
    let response = json!({"success":true,"interface_version":2,"scope":"offline","applied":false,
        "mode":result.mode,"settings":target.settings,"diagnostics":result.diagnostics,
        "locked":options.locked,"strength":options.strength,
        "source_unchanged":true,"source_sha256":target.source_sha256,
        "preview_path":preview_path,"preview_dimensions":[preview.width(),preview.height()],
        "project_path":project_path,"response_path":response_path});
    write_json_new(&response_path, &response)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_creates_editable_project_without_reference_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let source = path.join("original.png");
        image::RgbImage::from_fn(80, 40, |x, y| image::Rgb([x as u8, y as u8, 130]))
            .save(&source)
            .unwrap();
        let before = digest(&source).unwrap();
        let recipe = path.join("recipe.json");
        write_json_new(&recipe, &json!({"blueSat":-18,"exposure":1.5})).unwrap();
        let input = path.join("match.json");
        write_json_new(&input,&json!({"source":"original.png","reference":"recipe.json","output_dir":"out",
            "mode":"copy","adjustments":{"exposure":0.3},"locked":["exposure"],"fields":["blueSat","exposure"]})).unwrap();
        let first = run(&input).unwrap();
        assert_eq!(first["settings"]["blueSat"].as_f64(), Some(-18.));
        assert!(run(&input).is_err());
        assert!(path.join("out/response.json").is_file() && path.join("out/preview.png").is_file());
        fs::remove_file(recipe).unwrap();
        let loaded = core::load_workspace(&path.join("out/edit.chromora")).unwrap();
        assert_eq!(loaded.photos.len(), 1);
        assert_eq!(loaded.photos[0].settings.exposure, 0.3);
        assert_eq!(loaded.photos[0].settings.blue_sat, -18.);
        assert_eq!(before, digest(&source).unwrap());
    }
}
