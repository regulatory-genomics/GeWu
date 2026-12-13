"""External-publisher fixture. All source and signing material is temporary."""
import hashlib
import json
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from skm_publish.store import publish


def pin(directory):
    files = {}
    for path in sorted(directory.rglob("*")):
        if path.is_file():
            data = path.read_bytes()
            files[path.relative_to(directory).as_posix()] = {
                "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data),
                "mode": 0o755 if path.stat().st_mode & 0o111 else 0o644,
            }
    return hashlib.sha256(json.dumps(
        files, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


root, base, version = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
source = root / "source"
skill = source / "method"
(skill / "resources").mkdir(parents=True, exist_ok=True)
(skill / "scripts").mkdir(exist_ok=True)
(skill / "SKILL.md").write_text(
    "---\nname: original-name\ndescription: Hosted method\n---\nRead resources/notes.txt before answering.\n")
(skill / "resources/notes.txt").write_text(f"HOSTED_COMPANION_{version}")
(skill / "scripts/helper.py").write_text("print('COMPLETE_HELPER')\n")
(skill / "scripts/helper.py").chmod(0o755)
expert = source / "reader"
expert.mkdir(exist_ok=True)
(expert / "expert.yaml").write_text(
    "schema_version: 1\nid: test/reader\nversion: 0.1.0\ndescription: Hosted reader\n"
    "base: agent\ninstructions: instructions.md\nnative_tools: [skill, read_file]\n"
    f"skills:\n  comparative: {{ref: 'local:{pin(skill)}', required: true}}\n")
(expert / "instructions.md").write_text("Load the method and read its companion.")
key = root / "key.pem"
if not key.exists():
    key.write_bytes(Ed25519PrivateKey.generate().private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    key.chmod(0o600)
descriptor = {
    "repository": "skill-host-fixture", "key_id": "fixture",
    "skills": [{"id": "test/method", "source": "method", "version": version, "sha256": pin(skill)}],
    "experts": [{"id": "test/reader", "source": "reader", "version": version, "sha256": pin(expert)}],
}
print(json.dumps(publish(source, descriptor, root / "public", base, key)))
