-- Open-ended enum columns (`driver`, `purpose`, `origin`, `kind`) are stored
-- as plain `text` and validated in Rust so adding new variants never forces a
-- SQLite table-rebuild migration.

create table environments (
    -- Environment::id
    id text primary key,
    -- Optional unique user-assigned name (e.g. `debmagic env launch --name foo`)
    name text unique,
    -- DriverType::as_str / DriverType::from_name
    driver text not null,
    package_name text not null default '',
    package_identifier text not null default '',
    -- Empty string for standalone environments not tied to a source tree
    source_dir text not null default '',
    root_dir text not null,
    -- Distro::as_str / Distro::parse, free-form for custom distros
    distro_family text not null,
    distro_codename text not null,
    distro_version text not null,
    distro_is_devel integer not null check (distro_is_devel in (0, 1)),
    -- Persistence::as_str / Persistence::from_name
    persistence text not null check (persistence in ('no', 'on-failure', 'always')),
    -- EnvironmentPurpose::as_str / EnvironmentPurpose::from_name
    purpose text not null,
    -- EnvironmentOrigin::as_str / EnvironmentOrigin::from_name
    origin text not null default 'managed',
    -- Ephemeral/isolated slot nonce; empty for the default slot or named envs
    slot text not null default '',
    -- the command holding the Environment, see Process
    owner_pid integer,
    owner_pid_start integer,
    destroying integer not null default 0 check (destroying in (0, 1)),
    -- JSON object from Driver::driver_metadata
    driver_metadata text not null default '{}',
    -- unix time of the last apt upgrade, null for never
    apt_updated_at integer
) strict;

-- `debmagic env shell` sessions, see Process
create table attachments (
    id integer primary key autoincrement,
    environment_id text not null references environments(id) on delete cascade,
    pid integer not null,
    pid_start integer
) strict;

create table invocations (
    id integer primary key autoincrement,
    -- InvocationKind::as_str / InvocationKind::from_name
    kind text not null,
    source_dir text not null,
    package_name text not null,
    package_version text not null,
    distro_family text not null,
    distro_codename text not null,
    distro_version text not null,
    distro_is_devel integer not null check (distro_is_devel in (0, 1)),
    driver text,
    success integer not null check (success in (0, 1)),
    changes_path text,
    environment_id text references environments(id) on delete set null,
    -- unix time
    created_at integer not null
) strict;
