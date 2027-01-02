import { describe, it, expect } from 'vitest';
import { render, screen } from '@testing-library/react';
import { BuildProfileBadge } from './BuildProfileBadge';

const ID = 'build-profile-badge-primary';

function draw(
  observed: string | null | undefined,
  configured: string | undefined = 'release-checked',
  apiResponding = true,
) {
  render(
    <BuildProfileBadge
      observed={observed}
      configured={configured}
      apiResponding={apiResponding}
      runnerName="primary"
    />,
  );
}

describe('BuildProfileBadge', () => {
  it('warns when the primary runs another profile than configured', () => {
    draw('debug');
    expect(screen.getByTestId(ID)).toHaveTextContent('debug build');
    expect(screen.getByTestId(ID)).toHaveClass('badge-warning');
  });

  it('is silent when observed matches configured', () => {
    draw('release-checked');
    expect(screen.queryByTestId(ID)).not.toBeInTheDocument();
  });

  it('announces an opted-in debug primary without warning', () => {
    draw('debug', 'dev');
    expect(screen.getByTestId(ID)).toHaveTextContent('debug (opt-in)');
    expect(screen.getByTestId(ID)).toHaveClass('badge-secondary');
  });

  it('warns on a debug build when the configured profile has not been read', () => {
    // Rendered directly: passing `undefined` to `draw` takes its default.
    render(
      <BuildProfileBadge
        observed="debug"
        configured={undefined}
        apiResponding
        runnerName="primary"
      />,
    );
    expect(screen.getByTestId(ID)).toHaveClass('badge-warning');
  });

  it('reads a null observation as unknown, never debug', () => {
    draw(null);
    expect(screen.getByTestId(ID)).toHaveTextContent('profile: unknown');
    expect(screen.getByTestId(ID)).not.toHaveTextContent('debug');
  });

  it('renders nothing for an unanswering runner or an older supervisor', () => {
    draw(null, 'release-checked', false);
    draw(undefined);
    expect(screen.queryByTestId(ID)).not.toBeInTheDocument();
  });
});
