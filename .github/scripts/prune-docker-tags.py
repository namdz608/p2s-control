#!/usr/bin/env python3
"""Delete Docker Hub tags so only the newest image digests remain."""

import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request


def request(url, token=None, method="GET"):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            body = response.read().decode()
            return response.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as error:
        detail = error.read().decode(errors="replace")[:300]
        raise SystemExit(f"{method} {url} failed: {error.code} {detail}") from error


def login(username, password):
    payload = json.dumps({"username": username, "password": password}).encode()
    req = urllib.request.Request(
        "https://hub.docker.com/v2/users/login/",
        data=payload,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=60) as response:
        return json.load(response)["token"]


def list_tags(token, namespace, repository):
    tags = []
    url = (
        "https://hub.docker.com/v2/repositories/"
        f"{urllib.parse.quote(namespace)}/{urllib.parse.quote(repository)}/tags?page_size=100"
    )
    while url:
        _status, page = request(url, token)
        tags.extend(page.get("results") or [])
        url = page.get("next")
    return tags


def tags_to_delete(tags, keep):
    grouped = {}
    for tag in tags:
        digest = tag.get("digest") or f"tag:{tag['name']}"
        updated = tag.get("last_updated") or tag.get("tag_last_pushed") or ""
        entry = grouped.setdefault(digest, {"updated": "", "names": []})
        entry["names"].append(tag["name"])
        if updated > entry["updated"]:
            entry["updated"] = updated
    newest = sorted(grouped, key=lambda digest: grouped[digest]["updated"], reverse=True)
    retained = set(newest[:keep])
    delete = []
    for digest, entry in grouped.items():
        if digest in retained:
            continue
        delete.extend(entry["names"])
    kept = [name for digest in newest[:keep] for name in grouped[digest]["names"]]
    return kept, delete


def main():
    dry_run = "--dry-run" in sys.argv
    args = [arg for arg in sys.argv[1:] if arg != "--dry-run"]
    if len(args) != 2:
        raise SystemExit(
            "Usage: prune-docker-tags.py [--dry-run] <namespace/repository> <keep>"
        )
    image, keep_text = args
    namespace, separator, repository = image.partition("/")
    if not separator or not namespace or not repository:
        raise SystemExit("Image must look like namespace/repository")
    try:
        keep = int(keep_text)
    except ValueError:
        raise SystemExit("Keep count must be an integer") from None
    if keep < 1:
        raise SystemExit("Keep count must be at least 1")

    username = os.environ.get("DOCKER_USERNAME", "")
    password = os.environ.get("DOCKER_PASSWORD", "")
    if not username or not password:
        raise SystemExit("DOCKER_USERNAME and DOCKER_PASSWORD are required")

    token = login(username, password)
    tags = list_tags(token, namespace, repository)
    kept, delete = tags_to_delete(tags, keep)
    print(f"Keeping {len(kept)} tags on the newest {keep} images: {', '.join(kept)}")
    if not delete:
        print("Nothing to delete")
        return
    print(f"Deleting {len(delete)} tags")
    for name in delete:
        if dry_run:
            print(f"dry-run delete {name}")
            continue
        encoded = urllib.parse.quote(name, safe="")
        url = (
            "https://hub.docker.com/v2/repositories/"
            f"{urllib.parse.quote(namespace)}/{urllib.parse.quote(repository)}/tags/{encoded}/"
        )
        request(url, token, method="DELETE")
        print(f"deleted {name}")


if __name__ == "__main__":
    main()
