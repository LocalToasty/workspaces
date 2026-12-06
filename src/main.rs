use chrono::Utc;
use chown::chown;
use clap::Parser;
use create::create;
use db_schema::{NEWEST_DB_VERSION, UPDATE_DB};
use errors::Context;
use expire::expire;
use extend::extend;
use filesystems::filesystems;
use list::list;
use maintain::maintain;
use rename::rename;
use rusqlite::{backup, Connection};
use std::{
    collections::HashMap, error::Error, ffi::OsStr, fs, os::unix::fs::MetadataExt, path::Path,
    process, time::Duration,
};
use users::{get_current_uid, get_current_username};

mod chown;
mod cli;
mod config;
mod create;
mod db_schema;
mod errors;
mod expire;
mod extend;
mod filesystems;
mod format;
mod list;
mod maintain;
mod rename;
mod share;
mod userinfo;
mod zfs;

enum ExitCodes {
    /// The user tried executing an action they have no rights to do,
    /// i.e. expiring another user's workspace
    InsufficientPrivileges = 1,
    /// The user tried creating / extending a workspace on a disabled filesystem
    FsDisabled,
    /// The user tried creating / extending a workspace with too long a duration
    TooHighDuration,
    /// The workspace specified by a user does not exist
    UnknownWorkspace,
    /// The user tried to create a workspace that already exists
    WorkspaceExists,
    /// No filesystem given and no default specified in configuration file
    NoFilesystemSpecified,
    /// The disk holding the database (or a workspace) has no space left
    StorageFull,
    /// The database could not be read or written
    DatabaseError,
    /// An unexpected internal error, i.e. a bug in workspaces
    InternalError,
    /// The user a workspace was to be handed to does not exist
    UnknownUser,
}

fn to_volume_string(root: &str, user: &str, name: &str) -> String {
    format!("{}/{}/{}", root, user, name)
}

/// Warns if we would not be able to notify `username` by email.
///
/// Where the user's own `~/.config/workspaces.toml` is the source of the
/// address, this points at that file, which they can fix themselves. Where the
/// directory is, there is nothing for them to edit, so we only warn when it
/// actually holds no usable address for them.
fn warn_missing_email_for_user(username: &str, smtp: &Option<config::SmtpConfig>) {
    let Some(smtp_config) = smtp else {
        // No SMTP configuration at all: nothing is ever sent, but the user's
        // own configuration file is still the thing to fix
        warn_missing_email_in_file(username);
        return;
    };

    if smtp_config.recipient_source == config::RecipientSource::File {
        warn_missing_email_in_file(username);
        return;
    }

    let maintain::Recipient::Skip(reason) = maintain::resolve_recipient(username, smtp_config)
    else {
        return;
    };

    let hint = if smtp_config.recipient_source == config::RecipientSource::SssdThenFile {
        "💡  Please ask your IT department to add an email address to this account,
    or configure one for it directly:
    mkdir -p ~/.config && echo 'email = \"you@example.org\"' > ~/.config/workspaces.toml"
    } else {
        "💡  Please ask your IT department to add an email address to this account."
    };

    eprintln!(
        "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
⚠️  [workspaces] No email notifications for `{username}`
    {reason}

{hint}
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n"
    );
}

/// Warns if `~USERNAME/.config/workspaces.toml` is missing or lacks a valid `email`.
fn warn_missing_email_in_file(username: &str) {
    use std::fs;
    use users::{get_user_by_name, os::unix::UserExt};

    let Some(user) = get_user_by_name(username) else {
        eprintln!(
            "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
⚠️  [workspaces] Could not resolve user `{}` to check email config.
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n",
            username
        );
        return;
    };

    let path = user.home_dir().join(".config/workspaces.toml");
    let toml_str = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => {
            eprintln!(
                "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
⚠️  [workspaces] No email configured for notifications
    Missing file: {path}

💡  To fix this, run:
    mkdir -p {home}/.config && echo 'email = \"you@example.org\"' > {path}
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n",
                path = path.display(),
                home = user.home_dir().to_string_lossy()
            );
            return;
        }
    };

    // Parse and validate via existing type (ensures a valid email format)
    match toml::from_str::<crate::config::UserConfig>(&toml_str) {
        Ok(_) => {} // all good
        Err(_) => {
            eprintln!(
                "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
⚠️  [workspaces] Invalid or missing `email` in config:
    {path}

💡  To fix this, run:
    echo 'email = \"you@example.org\"' > {path}
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n",
                path = path.display()
            );
        }
    }
}

/// Print a fatal configuration error and exit.
///
/// Used when the configuration file is missing, unreadable, or malformed.
/// Emits a concise message asking the user to contact their system
/// administrator, since these are problems the user cannot fix themselves.
fn fatal_config_error(detail: &str) -> ! {
    eprintln!(
        "Error: {detail}\n\
         \n\
         Workspaces is not properly configured. Please contact your system administrator."
    );
    process::exit(1);
}

fn main() {
    // Make sure even a bug reads as something other than a Rust panic
    errors::install_panic_hook();

    if let Err(error) = run() {
        // Explain the failure in terms the user can act on, and exit with a
        // code matching it
        errors::report(error.as_ref());
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    // Read config
    let config_file = fs::File::open(config::CONFIG_PATH).unwrap_or_else(|e| {
        fatal_config_error(&format!("could not open configuration file: {e}"));
    });
    let metadata = config_file.metadata().unwrap_or_else(|e| {
        fatal_config_error(&format!("could not read configuration file metadata: {e}"));
    });
    if (metadata.mode() & 0o077) != 0 {
        fatal_config_error("configuration file permissions are too liberal (expected 600)");
    }
    let toml_str = fs::read_to_string(config::CONFIG_PATH).unwrap_or_else(|e| {
        fatal_config_error(&format!("could not read configuration file: {e}"));
    });
    let config: config::Config = toml::from_str(&toml_str).unwrap_or_else(|e| {
        fatal_config_error(&format!("error parsing configuration file: {e}"));
    });

    // A setting we don't know is a setting that does nothing; say so, rather
    // than leaving the admin to wonder why it has no effect
    let unknown_keys = config.unknown_keys();
    if !unknown_keys.is_empty() {
        eprintln!(
            "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
⚠️  [workspaces] Unknown settings in {path}, which are ignored:
{keys}
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n",
            path = config::CONFIG_PATH,
            keys = unknown_keys
                .iter()
                .map(|key| format!("    {key}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    let args = cli::Args::parse();

    // Warn for the invoking user on every CLI run, but stay quiet in
    // machine-readable modes (csv/json) so the output stays parseable.
    if matches!(args.format, cli::OutputFormat::Table) {
        if let Some(me) = get_current_username() {
            warn_missing_email_for_user(&me.to_string_lossy(), &config.smtp);
        }
    }

    let mut conn = Connection::open(&config.db_path).context(format!(
        "could not open the workspaces database at {}",
        config.db_path.display()
    ))?;
    conn.pragma_update(None, "foreign_keys", true)
        .context("could not prepare the workspaces database")?;

    update_database_schema_if_necessary(&mut conn)
        .context("could not update the workspaces database to the current schema")?;

    match args.command {
        cli::Command::Create {
            filesystem_name,
            workspace_name: name,
            duration,
            user,
        } => {
            // Warn for target user
            warn_missing_email_for_user(&user, &config.smtp);

            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            create(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &name,
                &duration,
                &config.smtp, // pass SMTP
            )
        }
        cli::Command::List {
            filter_users,
            filter_filesystems,
            output,
        } => list(
            &conn,
            &config.filesystems,
            &filter_users,
            &filter_filesystems,
            &output,
            &args.format,
        ),
        cli::Command::Rename {
            src_workspace_name,
            dest_workspace_name,
            user,
            filesystem_name,
        } => {
            // Warn for target user
            warn_missing_email_for_user(&user, &config.smtp);

            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            rename(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &src_workspace_name,
                &dest_workspace_name,
            )
        }
        cli::Command::Chown {
            name,
            new_user,
            user,
            filesystem_name,
        } => {
            // Warn for the user who is going to get the notifications from now on
            warn_missing_email_for_user(&new_user, &config.smtp);

            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            chown(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &name,
                &new_user,
                &config.smtp,
            )
        }
        cli::Command::Extend {
            filesystem_name,
            name,
            user,
            duration,
        } => {
            // Warn for target user
            warn_missing_email_for_user(&user, &config.smtp);

            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            extend(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &name,
                &duration,
                &config.smtp, // pass SMTP
            )
        }
        cli::Command::Share {
            filesystem_name,
            name,
            other_user,
            read_write,
            revoke,
            user,
        } => {
            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            share::share(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &name,
                &other_user,
                read_write,
                revoke,
            )
        }
        // Correct single Expire arm
        cli::Command::Expire {
            filesystem_name,
            name,
            user,
            delete_on_next_clean,
        } => {
            // Warn for target user
            warn_missing_email_for_user(&user, &config.smtp);

            let filesystem_name = filesystem_or_default_or_exit(
                &filesystem_name,
                &config.filesystems,
                &config.default_filesystem,
            );
            expire(
                &mut conn,
                &filesystem_name,
                &config
                    .filesystems
                    .get(&filesystem_name)
                    .expect("unknown filesystem"),
                &user,
                &name,
                delete_on_next_clean,
                &config.smtp, // pass SMTP
            )
        }
        cli::Command::Filesystems { output } => {
            filesystems(&config.filesystems, output, &args.format)
        }
        cli::Command::Maintain => {
            // Admins only
            if get_current_uid() != 0 {
                eprintln!("You are not allowed to execute this operation");
                process::exit(ExitCodes::InsufficientPrivileges as i32);
            }

            maintain(&mut conn, &config.filesystems, &config.smtp)
        }

        cli::Command::NotifyTest { user, to } => {
            // Warn for target user
            warn_missing_email_for_user(&user, &config.smtp);

            // Admins only
            if get_current_uid() != 0 {
                eprintln!("You are not allowed to execute this operation");
                process::exit(ExitCodes::InsufficientPrivileges as i32);
            }
            // Require SMTP configuration
            let Some(smtp_cfg) = config.smtp.as_ref() else {
                eprintln!(
                    "SMTP is not configured. Please add an [smtp] block in {}",
                    config::CONFIG_PATH
                );
                process::exit(1);
            };
            maintain::notify_test(&user, to, smtp_cfg)
        }
    }
}

/// Horrible stateful filesystem name validation function
///
/// Returns with this order of preference:
/// - the given filesystem name if it exists
/// - the default filesystem, if specified in the config
/// - the only filesystem if there is only one
///
/// Otherwise, it terminates the program
fn filesystem_or_default_or_exit(
    filesystem_name: &Option<String>,
    filesystems: &HashMap<String, config::Filesystem>,
    default: &Option<String>,
) -> String {
    let filesystem_name: String = if let Some(name) = filesystem_name {
        name.clone()
    } else if let Some(name) = default {
        name.clone()
    } else if filesystems.len() == 1 {
        filesystems.keys().next().unwrap().clone()
    } else {
        eprintln!("Please specify a filesystem with `-f <FILESYSTEM>`");
        process::exit(ExitCodes::NoFilesystemSpecified as i32);
    };

    if filesystems.contains_key(&filesystem_name) {
        filesystem_name
    } else {
        eprint!("Invalid filesystem name. Please use one of the following:");
        for name in filesystems.keys() {
            eprint!(" {}", name);
        }
        eprintln!();
        process::exit(ExitCodes::UnknownWorkspace as i32);
    }
}

fn update_database_schema_if_necessary(
    source_db_conn: &mut Connection,
) -> Result<(), Box<dyn Error>> {
    let db_path = Path::new(
        source_db_conn
            .path()
            .ok_or("the workspaces database is not backed by a file")?,
    );

    let db_version: usize = source_db_conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("could not read the schema version of the database")?;

    if db_version > NEWEST_DB_VERSION {
        return Err(format!(
            "the database is at schema version {db_version}, while this version of workspaces \
             only knows versions up to {NEWEST_DB_VERSION}; it appears to have been created by \
             a newer version of workspaces"
        )
        .into());
    }

    if db_version == NEWEST_DB_VERSION {
        return Ok(());
    }

    // Back up current database in case we need it for roll-backs later
    let backup_path = db_path.with_file_name(format!(
        "{}-{}.db.bak",
        db_path
            .file_stem()
            .unwrap_or(OsStr::new("workspaces"))
            .to_string_lossy(),
        Utc::now().format("%Y%m%dT%H%M%S")
    ));

    let mut backup_dest_db = Connection::open(&backup_path).context(format!(
        "could not create a backup of the database at {}",
        backup_path.display()
    ))?;
    backup::Backup::new(source_db_conn, &mut backup_dest_db)
        .context("could not start backing up the database")?
        .run_to_completion(4, Duration::from_millis(250), None)
        .context(format!(
            "could not back up the database to {}",
            backup_path.display()
        ))?;

    // Iteratively apply necessary database updates
    for (version, update_proc) in UPDATE_DB.iter().enumerate().skip(db_version) {
        update_proc(source_db_conn).context(format!(
            "could not update the database to schema version {}",
            version + 1
        ))?;
    }

    Ok(())
}
