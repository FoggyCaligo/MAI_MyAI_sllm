"""Connect Google Workspace on the host for a configured MAI owner."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from mai.app.access import AccessPolicy, AccessRole
from mai.app.settings import load_runtime_settings
from mai.tools.google_workspace import SCOPES, credentials_path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--owner", required=True, help="MAI owner login ID")
    parser.add_argument("--client", type=Path, help="Google Desktop OAuth client JSON")
    parser.add_argument("--disconnect", action="store_true")
    args = parser.parse_args()
    load_runtime_settings(ROOT)
    policy = AccessPolicy.from_env_values(owner_users=os.environ.get("OWNER_USERS"), trial_users=os.environ.get("TRIAL_USERS"))
    principal = policy.configured_principal(args.owner)
    if principal.role is not AccessRole.OWNER:
        parser.error("Only an Owner account can connect Google.")
    path = credentials_path(ROOT, principal.db_id)
    if args.disconnect:
        path.unlink(missing_ok=True)
        print("Local Google credentials removed. Revoke access in Google Account to invalidate the grant.")
        return
    if not args.client:
        parser.error("--client is required")
    from google_auth_oauthlib.flow import InstalledAppFlow
    flow = InstalledAppFlow.from_client_secrets_file(str(args.client), scopes=SCOPES, autogenerate_code_verifier=True)
    credentials = flow.run_local_server(host="127.0.0.1", port=0, timeout_seconds=300, prompt="consent", authorization_prompt_message="")
    if not credentials.refresh_token or not credentials.has_scopes(SCOPES):
        raise RuntimeError("Google did not grant all requested scopes and offline access.")
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    payload = json.dumps({"client_id": credentials.client_id, "client_secret": credentials.client_secret,
                          "refresh_token": credentials.refresh_token})
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as out:
        temporary = Path(out.name)
        out.write(payload)
    try:
        temporary.chmod(0o600)
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)
    print("Google Workspace connected for this MAI owner.")


if __name__ == "__main__":
    main()
