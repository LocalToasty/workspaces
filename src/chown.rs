use std::{
    error::Error,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{self, Command},
};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use users::{get_current_uid, get_user_by_name};

use crate::{config, errors, errors::Context, share, to_volume_string, zfs, ExitCodes};

/// What became of the attempt to give a workspace a new owner in the database
#[derive(Debug, PartialEq)]
enum Reassignment {
    /// The workspace now belongs to the new owner
    Done {
        expiration_time: DateTime<Utc>,
        /// The workspace had been shared with the new owner, which they no
        /// longer need: the share has been forgotten
        was_shared_with_new_owner: bool,
    },
    /// There is no such workspace
    UnknownWorkspace,
    /// The new owner already has a workspace of this name
    TargetExists,
}

/// Hands a workspace over to another user.
///
/// A workspace is known under its owner's name in three places, all of which
/// have to change, or none of them:
///
/// 1. the database,
/// 2. the name of the dataset, `<root>/<user>/<name>`, and with it
/// 3. where the dataset is mounted.
///
/// ZFS takes care of the last two in one step, and refuses to do so while the
/// workspace is in use, as the dataset has to be unmounted to be renamed. That
/// step is done with the database transaction still open, so that it can be
/// rolled back should it fail.
///
/// Only then are the files handed to the new owner. This can take a while for
/// a large workspace and cannot be undone, so it is not part of the
/// all-or-nothing part above: should it fail, the workspace has moved, and the
/// error says how to finish the job.
pub fn chown(
    conn: &mut Connection,
    filesystem_name: &str,
    filesystem: &config::Filesystem,
    user: &str,
    name: &str,
    new_user: &str,
    smtp: &Option<config::SmtpConfig>,
) -> Result<(), Box<dyn Error>> {
    // Admins only
    if get_current_uid() != 0 {
        eprintln!("You are not allowed to execute this operation");
        process::exit(ExitCodes::InsufficientPrivileges as i32);
    }
    if user == new_user {
        eprintln!("The workspace already belongs to {}", user);
        process::exit(ExitCodes::WorkspaceExists as i32);
    }
    // The previous owner may be long gone from the directory, which is a good
    // reason to hand their workspace to somebody else. The new one must exist.
    let Some(new_owner) = get_user_by_name(new_user) else {
        eprintln!("There is no user named {}", new_user);
        process::exit(ExitCodes::UnknownUser as i32);
    };

    // Take the write lock right away, so that nothing else (say, `maintain`
    // deleting the workspace) happens in between our steps
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("could not start a database transaction")?;

    let (expiration_time, was_shared_with_new_owner) =
        match reassign(&transaction, filesystem_name, user, name, new_user)? {
            Reassignment::Done {
                expiration_time,
                was_shared_with_new_owner,
            } => (expiration_time, was_shared_with_new_owner),
            Reassignment::UnknownWorkspace => {
                eprintln!(
                    "Could not find a matching filesystem={}, user={}, name={}",
                    filesystem_name, user, name
                );
                process::exit(ExitCodes::UnknownWorkspace as i32);
            }
            Reassignment::TargetExists => {
                eprintln!(
                    "{} already has a workspace named {} on {}. \
                     Rename one of the two with `workspaces rename` first.",
                    new_user, name, filesystem_name
                );
                process::exit(ExitCodes::WorkspaceExists as i32);
            }
        };

    let src_volume = to_volume_string(&filesystem.root, user, name);
    let dest_volume = to_volume_string(&filesystem.root, new_user, name);

    let old_mountpoint: PathBuf = zfs::get_property(&src_volume, "mountpoint").context(format!(
        "could not find out where {} is mounted",
        src_volume
    ))?;
    // A dataset the database knows nothing about; `zfs rename` would refuse
    // as well, but could not say why
    if zfs::exists(&dest_volume).context(format!("could not look for {}", dest_volume))? {
        return Err(format!(
            "the dataset {} already exists, although no such workspace is registered; \
             nothing was changed",
            dest_volume
        )
        .into());
    }

    // Moving the dataset before committing keeps the database and the datasets
    // in sync should this fail: the transaction is rolled back when it goes
    // out of scope
    if let Err(error) = zfs::rename_with_parents(&src_volume, &dest_volume) {
        // ZFS renames a dataset by unmounting it, renaming it, and mounting it
        // again. Usually it is the first step which fails, and nothing has
        // happened; but should it have been the last, the dataset has moved
        undo_rename(&src_volume, &dest_volume);
        return Err(errors::with_context(
            format!(
                "could not move the dataset {} to {}; nothing was changed.\n\
                 Is the workspace still in use? No process may have files open in it or be \
                 running inside it. `lsof +f -- {}` lists those which do.",
                src_volume,
                dest_volume,
                old_mountpoint.display()
            ),
            error,
        ));
    }

    if let Err(error) = transaction.commit() {
        undo_rename(&src_volume, &dest_volume);
        return Err(errors::with_context(
            "could not save the workspace's new owner in the database",
            error,
        ));
    }

    // From here on the workspace has moved, and there is no going back

    let mountpoint: PathBuf = zfs::get_property(&dest_volume, "mountpoint").context(format!(
        "the workspace now belongs to {}, but its files were not handed over, \
         as it is unclear where {} is mounted",
        new_user, dest_volume
    ))?;

    // An expired workspace is read-only, which goes for its files' owners too
    let read_only = zfs::get_property::<String>(&dest_volume, "readonly")
        .context(format!("could not find out if {} is read-only", dest_volume))?
        == "on";
    if read_only {
        zfs::set_property(&dest_volume, "readonly", "off").context(format!(
            "the workspace now belongs to {}, but its files were not handed over, \
             as the dataset {} could not be made writable",
            new_user, dest_volume
        ))?;
    }

    let handed_over = hand_over_files(
        &mountpoint,
        new_owner.uid(),
        new_owner.primary_group_id(),
    );
    if handed_over.is_ok() && was_shared_with_new_owner {
        // Not worth failing over: the entries are merely redundant
        if let Err(error) = share::remove_acl_entries(&mountpoint.to_string_lossy(), new_user) {
            eprintln!(
                "Warning: could not remove the ACL entries {} had on the workspace \
                 while it was shared with them: {}",
                new_user, error
            );
        }
    }

    if read_only {
        zfs::set_property(&dest_volume, "readonly", "on").context(format!(
            "could not make the dataset {} read-only again",
            dest_volume
        ))?;
    }
    handed_over.context(format!(
        "the workspace now belongs to {} and is at {}, but not all of its files \
         could be handed over",
        new_user,
        mountpoint.display()
    ))?;

    println!(
        "Workspace {} of {} now belongs to {}, at {}",
        name,
        user,
        new_user,
        mountpoint.display()
    );

    // Tell both of them (best-effort)
    if let Some(smtp_cfg) = smtp.as_ref() {
        let host = hostname::get()
            .context("could not determine this host's name")?
            .to_string_lossy()
            .to_string();
        crate::maintain::notify_event_or_warn(
            new_user,
            smtp_cfg,
            "handed over",
            format!("Workspace {} on {} is now yours", name, host),
            format!(
                "Hello,\n\nThe workspace \"{}\" of {} on {} has been handed over to you by an administrator.\nFilesystem: {}\nMountpoint: {}\nExpiry: {}\n\nYou can extend it with:\n  workspaces extend -f {} -d <days> {}\n",
                name,
                user,
                host,
                filesystem_name,
                mountpoint.display(),
                expiration_time.format("%Y-%m-%d"),
                filesystem_name,
                name
            ),
        );
        crate::maintain::notify_event_or_warn(
            user,
            smtp_cfg,
            "handed over",
            format!("Workspace {} on {} was handed over to {}", name, host, new_user),
            format!(
                "Hello,\n\nYour workspace \"{}\" on {} has been handed over to {} by an administrator.\nFilesystem: {}\nIt is no longer at {}, and you no longer have access to it, unless {} shares it with you.\n",
                name,
                host,
                new_user,
                filesystem_name,
                old_mountpoint.display(),
                new_user
            ),
        );
    }

    Ok(())
}

/// Makes `new_user` the owner of a workspace in the database.
///
/// Nothing of this lasts unless the transaction is committed.
fn reassign(
    transaction: &Transaction,
    filesystem_name: &str,
    user: &str,
    name: &str,
    new_user: &str,
) -> Result<Reassignment, Box<dyn Error>> {
    let (workspace_id, expiration_time): (i64, DateTime<Utc>) = match transaction
        .prepare(
            "SELECT id, expiration_time FROM workspaces \
                WHERE filesystem = ?1 \
                    AND user = ?2 \
                    AND name = ?3",
        )
        .context("could not query the workspaces database")?
        .query_row((filesystem_name, user, name), |row| {
            Ok((row.get(0)?, row.get(1)?))
        }) {
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(Reassignment::UnknownWorkspace),
        res => res.context("could not look up the workspace in the database")?,
    };

    match transaction.execute(
        "UPDATE workspaces SET user = ?1 WHERE id = ?2",
        (new_user, workspace_id),
    ) {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(
            libsqlite3_sys::Error {
                code: libsqlite3_sys::ErrorCode::ConstraintViolation,
                ..
            },
            _,
        )) => return Ok(Reassignment::TargetExists),
        Err(error) => {
            return Err(errors::with_context(
                "could not change the workspace's owner in the database",
                error,
            ));
        }
    }

    // Nobody needs their own workspace shared with them
    let forgotten_shares = transaction
        .execute(
            "DELETE FROM shares WHERE workspace_id = ?1 AND user = ?2",
            (workspace_id, new_user),
        )
        .context("could not remove the new owner's share from the database")?;

    Ok(Reassignment::Done {
        expiration_time,
        was_shared_with_new_owner: forgotten_shares > 0,
    })
}

/// Moves the dataset back to where it came from, should it have moved.
///
/// For when the hand-over is being abandoned. If this fails as well there is
/// nothing left for us to try, so the admin is told what to do.
fn undo_rename(src_volume: &str, dest_volume: &str) {
    let moved = zfs::exists(dest_volume).unwrap_or(false);
    if !moved {
        return;
    }

    // Renaming mounts the dataset again as well. Where that fails once more
    // the dataset is back under its old name nevertheless.
    let renamed_back = zfs::rename(dest_volume, src_volume);
    if !zfs::exists(src_volume).unwrap_or(false) {
        eprintln!(
            "Warning: the dataset {src_volume} was moved to {dest_volume}, and could not be \
             moved back. The database still has it at its old place. To repair this, run:\n    \
             zfs rename {dest_volume} {src_volume}"
        );
    } else if renamed_back.is_err() && zfs::mount(src_volume).is_err() {
        eprintln!(
            "Warning: the dataset {src_volume} could not be mounted again. To repair this, \
             run:\n    zfs mount {src_volume}"
        );
    }
}

/// Gives the files of a workspace's previous owner to the new one.
///
/// The previous owner is whoever owns the workspace's top directory, rather
/// than who the database says: their account may no longer exist. Files of
/// others, written by users the workspace is shared with, stay theirs.
fn hand_over_files(mountpoint: &Path, new_uid: u32, new_gid: u32) -> Result<(), Box<dyn Error>> {
    let metadata = fs::metadata(mountpoint).context(format!(
        "could not find out who owns {}",
        mountpoint.display()
    ))?;

    if metadata.uid() != new_uid {
        run_chown(
            &format!("--from={}", metadata.uid()),
            &new_uid.to_string(),
            mountpoint,
        )?;
    }
    if metadata.gid() != new_gid {
        run_chown(
            &format!("--from=:{}", metadata.gid()),
            &format!(":{}", new_gid),
            mountpoint,
        )?;
    }

    Ok(())
}

/// Runs `chown -R -h <from> <to> -- <mountpoint>`.
///
/// `-h` is what makes this safe to run as root on files a user controls:
/// without it, `chown` would follow a symbolic link in the workspace and hand
/// over whatever it points at.
fn run_chown(from: &str, to: &str, mountpoint: &Path) -> Result<(), Box<dyn Error>> {
    let status = Command::new("chown")
        .args(["-R", "-h", from, to, "--"])
        .arg(mountpoint)
        .status()
        .context("could not run `chown`")?;
    if !status.success() {
        // Running `workspaces chown` again would not help: the workspace has
        // moved already, and its top directory may have changed hands, too
        return Err(errors::with_context(
            format!(
                "to finish, run:\n    chown -R -h {} {} -- {}",
                from,
                to,
                mountpoint.display()
            ),
            format!("`chown` exited with {}", status),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_schema::UPDATE_DB;

    /// An up-to-date database holding `alice/data`, shared with bob, and
    /// `bob/other`
    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        for update in UPDATE_DB {
            update(&mut conn).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO workspaces(id, filesystem, user, name, expiration_time) VALUES \
                (1, 'bulk', 'alice', 'data', '2030-01-01T00:00:00Z'), \
                (2, 'bulk', 'bob', 'other', '2030-01-01T00:00:00Z'); \
             INSERT INTO shares(workspace_id, user, read_write) VALUES (1, 'bob', 1), (1, 'carol', 0); \
             INSERT INTO notifications(workspace_id, timestamp) VALUES (1, '2029-01-01T00:00:00Z');",
        )
        .unwrap();
        conn
    }

    fn owner(conn: &Connection, id: i64) -> String {
        conn.query_row("SELECT user FROM workspaces WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn a_workspace_is_handed_over_with_all_that_belongs_to_it() {
        let mut conn = database();
        let transaction = conn.transaction().unwrap();
        let outcome = reassign(&transaction, "bulk", "alice", "data", "dave").unwrap();
        transaction.commit().unwrap();

        assert!(matches!(
            outcome,
            Reassignment::Done {
                was_shared_with_new_owner: false,
                ..
            }
        ));
        assert_eq!(owner(&conn, 1), "dave");
        // Shares and the notification state stay with the workspace
        assert_eq!(count(&conn, "shares"), 2);
        assert_eq!(count(&conn, "notifications"), 1);
    }

    #[test]
    fn the_new_owners_share_is_forgotten() {
        let mut conn = database();
        let transaction = conn.transaction().unwrap();
        let outcome = reassign(&transaction, "bulk", "alice", "data", "bob").unwrap();
        transaction.commit().unwrap();

        assert!(matches!(
            outcome,
            Reassignment::Done {
                was_shared_with_new_owner: true,
                ..
            }
        ));
        assert_eq!(owner(&conn, 1), "bob");
        let shared_with: String = conn
            .query_row("SELECT user FROM shares WHERE workspace_id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(shared_with, "carol");
    }

    #[test]
    fn an_unknown_workspace_is_reported() {
        let mut conn = database();
        let transaction = conn.transaction().unwrap();

        assert_eq!(
            reassign(&transaction, "bulk", "alice", "nonesuch", "bob").unwrap(),
            Reassignment::UnknownWorkspace
        );
        assert_eq!(
            reassign(&transaction, "scratch", "alice", "data", "bob").unwrap(),
            Reassignment::UnknownWorkspace
        );
    }

    #[test]
    fn a_workspace_of_the_same_name_is_not_overwritten() {
        let mut conn = database();
        conn.execute("UPDATE workspaces SET name = 'data' WHERE id = 2", ())
            .unwrap();
        let transaction = conn.transaction().unwrap();

        assert_eq!(
            reassign(&transaction, "bulk", "alice", "data", "bob").unwrap(),
            Reassignment::TargetExists
        );
        drop(transaction);
        assert_eq!(owner(&conn, 1), "alice");
        assert_eq!(count(&conn, "shares"), 2);
    }

    #[test]
    fn nothing_changes_unless_committed() {
        let mut conn = database();
        {
            let transaction = conn.transaction().unwrap();
            reassign(&transaction, "bulk", "alice", "data", "bob").unwrap();
            // Dropped, as it is when moving the dataset fails
        }

        assert_eq!(owner(&conn, 1), "alice");
        assert_eq!(count(&conn, "shares"), 2);
    }
}
