use super::{Input, Job, encode::Encoder};
use crate::{
    db::{DatabaseConnection, export::stream},
    model::relation_edit::RowValues,
};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn resolve_parent(path: &Path) -> Result<PathBuf, String> {
    let parent = path.parent().ok_or("Choose a file name")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = parent
        .canonicalize()
        .map_err(|_| "Export directory is unavailable")?;
    if !dir.is_dir() {
        return Err("Export directory is not a directory".into());
    }
    Ok(dir)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Destination {
    pub path: PathBuf,
    parent: crate::persistence::FileIdentity,
}

pub(crate) fn destination(path: &Path) -> Result<Destination, String> {
    if path.to_string_lossy().trim().is_empty()
        || path.to_string_lossy().chars().any(char::is_control)
        || path.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR)
    {
        return Err("Enter a valid output file name".into());
    }
    let dir = resolve_parent(path)?;
    let parent = crate::persistence::FileIdentity::of(&dir.metadata().map_err(io_error)?);
    let target = dir.join(path.file_name().ok_or("Choose a file name")?);
    match target.symlink_metadata() {
        Ok(_) => Err("File already exists. Choose a new path.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Destination {
            path: target,
            parent,
        }),
        Err(_) => Err("Cannot check the output path".into()),
    }
}

fn io_error(e: std::io::Error) -> String {
    format!("Could not write export ({})", e.kind())
}

fn cancelled(replay: bool) -> String {
    if replay {
        "File not published. Database stop not confirmed.".into()
    } else {
        "Export cancelled. File not published.".into()
    }
}

/// Runs on a blocking worker. The driver invokes the sink synchronously, so
/// there is at most one encoded row awaiting the writer, even on slower disks.
pub(crate) fn write(
    job: Job,
    db: Option<DatabaseConnection>,
    progress: impl FnMut(usize, u64) + Send,
) -> Result<String, String> {
    write_with_sync(job, db, progress, sync_output)
}

fn write_with_sync(
    job: Job,
    db: Option<DatabaseConnection>,
    mut progress: impl FnMut(usize, u64) + Send,
    sync: impl Fn(&File, Option<&Path>) -> std::io::Result<()>,
) -> Result<String, String> {
    let replay = matches!(job.input, Input::Query(_));
    if job.cancel.is_cancelled() {
        return Err(cancelled(replay));
    }
    let path = &job.destination.path;
    if destination(path)? != job.destination {
        return Err("Output directory changed. Review the destination.".into());
    }
    let parent = path.parent().ok_or("Choose an export directory")?;
    let mut file = tempfile::Builder::new()
        .prefix(".lazydb-")
        .suffix(".partial")
        .tempfile_in(parent)
        .map_err(io_error)?;
    let mut rows = 0;
    let mut bytes = 0;
    let encoded = (|| {
        let encoder = Encoder::new(&job.columns, job.options);
        let mut writer = BufWriter::new(file.as_file_mut());
        if let Some(header) = encoder.header() {
            writeln!(writer, "{header}").map_err(io_error)?;
            bytes += header.len() as u64 + 1;
        }
        let mut last = Instant::now();
        let mut emit = |line: String| -> Result<(), String> {
            if job.cancel.is_cancelled() {
                return Err(cancelled(replay));
            }
            writeln!(writer, "{line}").map_err(io_error)?;
            bytes += line.len() as u64 + 1;
            rows += 1;
            if last.elapsed() >= Duration::from_millis(150) {
                progress(rows, bytes);
                last = Instant::now();
            }
            Ok(())
        };
        match &job.input {
            Input::Snapshot(values) => {
                for (i, row) in values.iter().enumerate() {
                    emit(encoder.record(row.iter(), i + 1)?)?;
                }
            }
            Input::Query(plan) => {
                let db = db.ok_or("Connection changed. Refresh the result.")?;
                let mut i = 0;
                let result = tokio::runtime::Handle::current().block_on(stream(
                    &db,
                    &plan.plan,
                    &job.cancel,
                    |row| {
                        i += 1;
                        emit(encoder.record(row.iter(), i)?)
                    },
                ));
                if job.cancel.is_cancelled() {
                    return Err(cancelled(true));
                }
                result?;
            }
        }
        writer.flush().map_err(io_error)?;
        sync(writer.get_ref(), None).map_err(io_error)?;
        progress(rows, bytes);
        if destination(path)? != job.destination {
            return Err("The output directory changed.".into());
        }
        if job.cancel.is_cancelled() {
            return Err(cancelled(replay));
        }
        Ok(())
    })();
    // Once publication succeeds, cancellation can no longer retract the file.
    let error = match encoded {
        Err(e) => e,
        Ok(()) => match file.persist_noclobber(path) {
            Ok(published) => {
                if sync(&published, Some(parent)).is_err() {
                    return Err(format!(
                        "Published {} ({rows} rows), durability not confirmed",
                        path.display()
                    ));
                }
                return Ok(format!("{rows} rows · {bytes} bytes · {}", path.display()));
            }
            Err(e) => {
                file = e.file;
                io_error(e.error)
            }
        },
    };
    let temporary = file.path().to_owned();
    if file.close().is_err() {
        return Err(format!("{error}. Could not remove {}", temporary.display()));
    }
    Err(error)
}

// Only the published name needs the extra directory sync.
fn sync_output(file: &File, _published_parent: Option<&Path>) -> std::io::Result<()> {
    file.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = _published_parent {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn clipboard(
    encoder: &Encoder<'_>,
    rows: &[RowValues],
    limit: usize,
) -> Result<String, String> {
    let mut text = encoder.header().unwrap_or_default();
    if rows.is_empty() {
        return Err("No rows to copy".into());
    }
    for (i, row) in rows.iter().enumerate() {
        let line = encoder.record(row.iter(), i + 1)?;
        if i > 0 || !text.is_empty() {
            text.push('\n')
        }
        if text.len().saturating_add(line.len()) > limit {
            return Err("Clipboard limit exceeded. Choose File instead.".into());
        }
        text.push_str(&line);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{query::ColumnMeta, value::CellValue};
    fn job(dir: &Path) -> Job {
        Job {
            id: uuid::Uuid::new_v4(),
            destination: destination(&dir.join("example.csv")).unwrap(),
            columns: vec![ColumnMeta {
                name: "name".into(),
                type_name: "text".into(),
            }],
            options: super::super::encode::Options::new(true),
            input: Input::Snapshot(vec![
                vec![CellValue::Null].into(),
                vec![CellValue::Text(String::new())].into(),
            ]),
            cancel: Default::default(),
        }
    }
    #[test]
    fn snapshot_is_exclusive_and_zero_rows_keeps_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = job(dir.path());
        let path = j.destination.path.clone();
        write(j.clone(), None, |_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "name\n\\N\n\"\"\n");
        assert!(write(j.clone(), None, |_, _| {}).is_err());
        j.destination = destination(&dir.path().join("empty.csv")).unwrap();
        j.input = Input::Snapshot(vec![]);
        write(j.clone(), None, |_, _| {}).unwrap();
        assert_eq!(
            std::fs::read_to_string(j.destination.path).unwrap(),
            "name\n"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "name\n\\N\n\"\"\n");
    }
    #[cfg(unix)]
    #[test]
    fn replacing_the_reviewed_directory_aborts_before_creating_any_file() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        std::fs::create_dir(&output).unwrap();
        let j = job(&output);
        std::fs::rename(&output, root.path().join("old")).unwrap();
        std::fs::create_dir(&output).unwrap();
        let error = write(j, None, |_, _| panic!()).unwrap_err();
        assert!(error.contains("directory changed"));
        assert_eq!(std::fs::read_dir(output).unwrap().count(), 0);
    }

    #[test]
    fn out_of_space_before_publication_and_directory_sync_failure_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let j = job(dir.path());
        let path = &j.destination.path;
        let disk_full = write_with_sync(
            j.clone(),
            None,
            |_, _| {},
            |_, parent| {
                assert!(parent.is_none());
                Err(std::io::ErrorKind::StorageFull.into())
            },
        )
        .unwrap_err();
        assert!(disk_full.contains("Could not write export"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let warning = write_with_sync(
            j.clone(),
            None,
            |_, _| {},
            |file, parent| {
                if parent.is_some() {
                    assert!(path.exists());
                    return Err(std::io::Error::other("directory sync failed"));
                }
                file.sync_all()
            },
        )
        .unwrap_err();
        assert!(warning.contains("Published") && warning.contains("durability not confirmed"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "name\n\\N\n\"\"\n");
    }

    #[test]
    fn a_late_cancel_does_not_hide_a_successfully_published_file() {
        let dir = tempfile::tempdir().unwrap();
        let j = job(dir.path());
        let result = write_with_sync(
            j.clone(),
            None,
            |_, _| {},
            |file, parent| {
                if parent.is_some() {
                    j.cancel.cancel();
                }
                sync_output(file, parent)
            },
        )
        .unwrap();
        assert!(j.cancel.is_cancelled());
        assert!(result.contains("2 rows"));
        assert!(j.destination.path.is_file());
    }

    #[test]
    fn cancellation_decode_failure_and_racing_writers_leave_no_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = job(dir.path());
        let cancel = j.cancel.clone();
        assert!(write(j, None, |_, _| cancel.cancel()).is_err());
        j = job(dir.path());
        j.input = Input::Snapshot(vec![Vec::new().into()]);
        assert!(write(j, None, |_, _| {}).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let j = job(dir.path());
        let path = j.destination.path.clone();
        assert!(write(j, None, |_, _| std::fs::write(&path, "previous").unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
