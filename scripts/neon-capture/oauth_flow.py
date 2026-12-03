#!/usr/bin/env python3
"""A user's authorization code flow against a branch's Neon Auth OAuth server, as a stack
gateway runs it (#509).

    oauth_flow.py <neon-auth-status.json> <oauth-client-create.out> <web origin> <resource>...

Signs a new user up with e-mail and password, authorizes the confidential client (PKCE, every
`resource`) as that user, exchanges the code with HTTP Basic client authentication, then
refreshes. Prints JSON: each step's status, the token responses' fields (not their values) and
the decoded JWT headers and claims. The tokens themselves, the session and the password never
leave this process. `user_id` is there for the caller to delete the user afterwards.

Standard library only. The origin is a trusted domain, which Neon Auth wants on every POST.
"""

import base64
import hashlib
import http.cookiejar
import json
import secrets
import sys
import urllib.error
import urllib.parse
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def first_json(path: str):
    """The JSON a CLI verb printed, ignoring any WARNING line after it."""
    value, _ = json.JSONDecoder().raw_decode(open(path).read().lstrip())
    return value


def b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def decode(jwt: str) -> dict:
    parts = jwt.split(".")
    if len(parts) != 3:
        return {"opaque": True}
    part = lambda p: json.loads(base64.urlsafe_b64decode(p + "=" * (-len(p) % 4)))
    return {"header": part(parts[0]), "claims": part(parts[1])}


def fields(token: dict) -> dict:
    """A token response without its tokens."""
    return {
        "keys": sorted(token),
        **{k: token[k] for k in ("token_type", "expires_in", "scope") if k in token},
    }


def main() -> None:
    status_file, client_file, origin, *resources = sys.argv[1:]
    base = first_json(status_file)["base_url"]
    client = first_json(client_file)
    redirect = client["redirect_uris"][0]
    jar = http.cookiejar.CookieJar()
    opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar), NoRedirect)

    def call(method, path, body=None, headers=None, form=None):
        h = {"Origin": origin, **(headers or {})}
        data = None
        if form is not None:
            data = urllib.parse.urlencode(form).encode()
            h["Content-Type"] = "application/x-www-form-urlencoded"
        elif body is not None:
            data = json.dumps(body).encode()
            h["Content-Type"] = "application/json"
        req = urllib.request.Request(base + path, data=data, headers=h, method=method)
        try:
            r = opener.open(req)
        except urllib.error.HTTPError as e:
            r = e
        return r.status, r.headers, r.read().decode()

    out: dict = {}
    user = {
        "email": f"trestle-capture-{secrets.token_hex(4)}@example.com",
        "password": secrets.token_urlsafe(18),
        "name": "Trestle Capture",
    }
    s, _, b = call("POST", "/sign-up/email", user)
    created = json.loads(b).get("user", {}) if s == 200 else {}
    out["sign_up"] = {"status": s, "user_keys": sorted(created), "emailVerified": created.get("emailVerified")}
    out["user_id"] = created.get("id")

    verifier = secrets.token_urlsafe(48)
    query = [
        ("response_type", "code"),
        ("client_id", client["client_id"]),
        ("redirect_uri", redirect),
        ("scope", "openid profile email offline_access"),
        ("state", "capture"),
        ("code_challenge", b64(hashlib.sha256(verifier.encode()).digest())),
        ("code_challenge_method", "S256"),
    ] + [("resource", r) for r in resources]
    s, h, _ = call("GET", "/oauth2/authorize?" + urllib.parse.urlencode(query))
    location = urllib.parse.urlsplit(h.get("Location", ""))
    params = urllib.parse.parse_qs(location.query)
    out["authorize"] = {
        "status": s,
        "redirect": f"{location.scheme}://{location.netloc}{location.path}",
        "params": sorted(params),
        "iss": params.get("iss", [None])[0],
    }
    code = params.get("code", [None])[0]
    if not code:
        print(json.dumps(out, indent=2))
        sys.exit("no authorization code")

    basic = {"Authorization": "Basic " + base64.b64encode(f"{client['client_id']}:{client['client_secret']}".encode()).decode()}
    form = [("grant_type", "authorization_code"), ("code", code), ("redirect_uri", redirect), ("code_verifier", verifier)]
    form += [("resource", r) for r in resources]
    s, _, b = call("POST", "/oauth2/token", headers=basic, form=form)
    out["token"] = {"status": s}
    if s != 200:
        out["token"]["error"] = b
        print(json.dumps(out, indent=2))
        sys.exit("token exchange failed")
    token = json.loads(b)
    out["token"].update(fields(token))
    out["access_token"] = decode(token["access_token"])
    if "id_token" in token:
        out["id_token"] = decode(token["id_token"])

    # Without client_secret_basic: the post form Envoy's oauth2 filter sends by default.
    s, _, b = call("POST", "/oauth2/token", form=[("grant_type", "refresh_token"), ("refresh_token", token["refresh_token"]),
                                                 ("client_id", client["client_id"]), ("client_secret", client["client_secret"])])
    out["refresh_post"] = {"status": s, **({"error": json.loads(b)} if s != 200 else {})}
    s, _, b = call("POST", "/oauth2/token", headers=basic, form=[("grant_type", "refresh_token"), ("refresh_token", token["refresh_token"])]
                   + [("resource", r) for r in resources])
    out["refresh"] = {"status": s}
    if s == 200:
        refreshed = json.loads(b)
        out["refresh"].update(fields(refreshed))
        out["refresh"]["aud"] = decode(refreshed["access_token"]).get("claims", {}).get("aud")
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
