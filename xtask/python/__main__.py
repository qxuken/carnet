"""Private runtime boundary for the typed Rust backup commands."""
import json
from pathlib import Path
import signal
import subprocess
import sys
from types import SimpleNamespace

from carnet_backup.operations import run


def terminate(*_):
    sys.exit("Backup operation interrupted")


def job(request):
    # Only paths and non-secret options cross the CLI boundary. Keep
    # credentials in the environment of the operation that needs them.
    options = dict(repository=None, generation=None, max_age_hours=None, expect_manifest=None)
    options.update(json.loads(request))
    for key in ("repository", "identity", "recipients", "receipt", "server_data"):
        if options.get(key) is not None:
            options[key] = Path(options[key])
    return SimpleNamespace(**options)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    try:
        run(job(sys.argv[1]))
    except subprocess.SubprocessError as e:
        sys.exit(f"Backup operation failed ({type(e).__name__}). Check the service and tool diagnostics.")
    except (OSError, RuntimeError, ValueError, KeyError, TypeError) as e:
        sys.exit(f"Backup operation failed. {e}")
