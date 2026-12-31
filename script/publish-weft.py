import json
import os
import re
import subprocess
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen


REPOSITORY = os.environ['GH_REPO']
REPOSITORY_URL = f"{os.environ['GITHUB_SERVER_URL']}/{REPOSITORY}"
TAG = os.environ['TAG']
COMMIT = os.environ['COMMIT']
STABLE_TAG = re.compile(r'v[0-9]+\.[0-9]+\.[0-9]+')
DOWNLOAD_START = '<!-- weft-downloads:start -->'
DOWNLOAD_END = '<!-- weft-downloads:end -->'


def lookup(path, *, optional=False):
    url = f"{os.environ['GITHUB_API_URL']}/repos/{REPOSITORY}/{path}"
    request = Request(url, headers={'Authorization': 'Bearer ' + os.environ['GH_TOKEN']})
    try:
        with urlopen(request, timeout=30) as response:
            return json.load(response)
    except HTTPError as error:
        if optional and error.code == 404:
            return None
        raise


def version(tag):
    return tuple(map(int, tag[1:].split('.')))


def previous_tag():
    # Latest can lag behind a published release that still lacks some installers.
    tags = subprocess.check_output([
        'gh', 'api', '--paginate', f'repos/{REPOSITORY}/releases?per_page=100',
        '--jq', '.[] | select(.draft == false and .prerelease == false) | .tag_name',
    ], text=True).splitlines()
    earlier = [tag for tag in tags if STABLE_TAG.fullmatch(tag) and version(tag) < version(TAG)]
    return max(earlier, key=version, default=None)


def new_notes():
    command = ['node', 'script/draft-weft-release-notes']
    previous = previous_tag()
    if previous:
        command.append(previous)
    return subprocess.check_output(command, text=True).strip()


def with_downloads(body, available):
    rows = [DOWNLOAD_START, '### 安装包下载', '', '| 系统 | 架构 | 安装包 |', '| --- | --- | --- |']
    for system, extension in [('Windows', 'exe'), ('macOS', 'dmg'), ('Linux', 'tar.gz')]:
        for arch, label in [('x86_64', 'x64'), ('aarch64', 'ARM64')]:
            name = f'Weft-{arch}.{extension}'
            if name in available:
                url = f'{REPOSITORY_URL}/releases/download/{TAG}/{name}'
                rows.append(f'| {system} | {label} | [{name}]({url}) |')
    rows.append(DOWNLOAD_END)
    table = '\n'.join(rows)
    before, start, remainder = body.partition(DOWNLOAD_START)
    _, end, after = remainder.partition(DOWNLOAD_END)
    if start and end:
        return before + table + after
    return (body + '\n\n' if body else '') + table


def publish():
    assets = [Path('installers') / row['asset'] for row in json.loads(os.environ['MATRIX'])]
    for asset in assets:
        if not asset.is_file() or not asset.stat().st_size:
            raise SystemExit(f'Missing or empty installer: {asset}')

    reference = lookup(f'git/ref/tags/{TAG}', optional=True)
    release = lookup(f'releases/tags/{TAG}', optional=True)
    if reference:
        target = reference['object']
        while target['type'] == 'tag':
            target = lookup('git/tags/' + target['sha'])['object']
        if target['sha'] != COMMIT:
            raise SystemExit(f'{TAG} points to another commit; build that commit or bump the version')
    elif release or os.environ['GITHUB_REF_TYPE'] == 'tag':
        raise SystemExit(f'Expected existing tag {TAG}')

    if release:
        if release['draft'] or release['prerelease'] or release.get('immutable'):
            raise SystemExit(f'{TAG} is not an editable stable release')
        subprocess.run(['gh', 'release', 'upload', TAG, *assets, '--clobber'], check=True)
        release = lookup(f'releases/tags/{TAG}')
        available = {asset['name'] for asset in release['assets']
                     if asset['state'] == 'uploaded' and asset['size'] > 0}
        body = release['body'] or ''
    else:
        available = {asset.name for asset in assets}
        body = new_notes()

    # The updater reads only /releases/latest and expects an installer for every architecture.
    missing = set(json.loads(os.environ['ALL_ASSETS'])) - available
    promote = False
    if missing:
        print('Not marking as Latest; missing: ' + ', '.join(sorted(missing)))
    else:
        latest = lookup('releases/latest', optional=True)
        if not latest:
            promote = True
        elif STABLE_TAG.fullmatch(latest['tag_name']):
            promote = version(TAG) > version(latest['tag_name'])

    notes = with_downloads(body, available)
    if release:
        if notes == body and not promote:
            return
        command = ['gh', 'release', 'edit', TAG]
        if promote:
            command.append('--latest')
    else:
        tag_options = ['--verify-tag'] if reference else ['--target', COMMIT]
        command = ['gh', 'release', 'create', TAG, *assets, *tag_options, '--title', f'Weft {TAG}',
                   '--latest' if promote else '--latest=false']
    subprocess.run([*command, '--notes-file', '-'], input=notes, text=True, check=True)


if __name__ == '__main__':
    publish()
