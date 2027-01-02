/// Which cargo profile the PRIMARY runner says it was built in, against the
/// one the supervisor is configured to build it in (plan
/// 2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it).
///
/// `observed` is `/runners[].build_profile` (the runner's own `/health`
/// `buildProfile`, a cargo directory name such as `debug`); `configured` is
/// `/builds` `primary_build_dir.profile` (`release-checked` or `dev`). A
/// `null` observation is UNKNOWN, never `debug`. An ABSENT one is a supervisor
/// that predates the field, and renders nothing.

interface BuildProfileBadgeProps {
  observed: string | null | undefined;
  configured: string | undefined;
  /// An unanswering runner's unknown profile is not news: its status says so.
  apiResponding: boolean;
  runnerName: string;
}

export function BuildProfileBadge({
  observed,
  configured,
  apiResponding,
  runnerName,
}: BuildProfileBadgeProps) {
  const expected = configured === 'dev' ? 'debug' : configured;
  let label: string;
  let warn = false;
  let title: string;
  if (observed === undefined) {
    return null;
  } else if (observed === null) {
    if (!apiResponding) return null;
    label = 'profile: unknown';
    title = 'The runner does not report which cargo profile it was built in.';
  } else if (expected !== undefined && observed !== expected) {
    warn = true;
    label = `${observed} build`;
    title = `The runner reports a ${observed} build; the supervisor is configured for ${expected}. See primary_build_profile on /health.`;
  } else if (observed === 'debug') {
    warn = expected === undefined;
    label = expected === 'debug' ? 'debug (opt-in)' : 'debug build';
    title = 'The runner reports an unoptimized (debug) build.';
  } else {
    return null;
  }
  return (
    <span
      data-testid={`build-profile-badge-${runnerName}`}
      className={`badge ${warn ? 'badge-warning' : 'badge-secondary'}`}
      style={{ fontSize: '0.7rem' }}
      title={title}
    >
      {label}
    </span>
  );
}
