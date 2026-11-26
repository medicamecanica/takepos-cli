#!/usr/bin/env python3
"""Empaqueta un modulo de Dolibarr como module_<nombre>-<version>.zip.

La version no se escribe a mano: se lee del descriptor que hay en el core del
modulo (core/modules/mod<Nombre>.class.php, `$this->version = '...'`), que es la
misma que muestra Dolibarr en la lista de modulos.

Uso:
    ./dev/package_module.py /data/var/www/html/napo/custom/takeposext
    ./dev/package_module.py <ruta del modulo> -o <carpeta de salida>

El zip queda con el modulo como raiz (takeposext/class/..., takeposext/core/...),
que es lo que espera Dolibarr al descomprimirlo en htdocs/custom/. En la carpeta
de salida se borran los module_*.zip anteriores antes de escribir el nuevo.
"""
import argparse
import hashlib
import re
import sys
import zipfile
from pathlib import Path

VERSION_RE = re.compile(r"\$this->version\s*=\s*['\"]([^'\"]+)['\"]")
# Formato esperado en el nombre del zip: 1.0.0, 1.1, ...
VERSION_OK = re.compile(r"^\d+\.\d+(\.\d+)*$")
NAME_RE = re.compile(r"\$this->name\s*=\s*['\"]([A-Za-z0-9_]+)['\"]")
# Nada de esto viaja al zip: ocultos (.goosehints, .git, .DS_Store), basura de
# editores/compilaciones y zips anteriores que hubiera dentro del modulo.
SKIP_NAMES = {"__MACOSX", "node_modules", ".git", ".svn", ".idea", ".vscode", ".DS_Store", "Thumbs.db"}
SKIP_SUFFIXES = (".pyc", ".swp", ".swo", "~", ".zip")


def fail(msg):
    print(f"error: {msg}", file=sys.stderr)
    raise SystemExit(1)


def descriptor(mod):
    """Descriptor del modulo: core/modules/mod<Nombre>.class.php."""
    found = sorted((mod / "core" / "modules").glob("mod*.class.php"))
    if not found:
        fail(f"no encuentro el descriptor en {mod / 'core' / 'modules'} (mod*.class.php)")
    if len(found) > 1:
        fail(f"hay mas de un descriptor: {', '.join(p.name for p in found)}")
    return found[0]


def read_version(mod, desc, name):
    """($this->version, $this->name) del descriptor; el nombre cae al del directorio."""
    text = desc.read_text(encoding="utf-8", errors="replace")
    m = VERSION_RE.search(text)
    if not m:
        fail(f"no encuentro $this->version en {desc}")
    n = NAME_RE.search(text)
    version = m.group(1)
    if not VERSION_OK.match(version):
        print(f"aviso: la version '{version}' de {desc.name} no tiene la forma X.Y[.Z]", file=sys.stderr)
    return version, (n.group(1) if n else name)


def wanted(path):
    """Ficheros que entran en el zip (relativos al modulo)."""
    return not any(part in SKIP_NAMES or part.startswith(".") for part in path.parts) and not path.name.endswith(SKIP_SUFFIXES)


def build(mod, name, target):
    """Escribe el zip con <name>/... como raiz y devuelve (ficheros, bytes)."""
    files = sorted(p for p in mod.rglob("*") if p.is_file() and wanted(p.relative_to(mod)))
    with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED) as z:
        dirs = set()
        for p in files:
            rel = p.relative_to(mod)
            for parent in list(rel.parents)[:-1]:
                if parent.as_posix() not in dirs:
                    dirs.add(parent.as_posix())
                    z.writestr(f"{name}/{parent.as_posix()}/", "")
            z.write(p, f"{name}/{rel.as_posix()}")
    return len(files), target.stat().st_size


def main():
    ap = argparse.ArgumentParser(description="Empaqueta un modulo de Dolibarr con la version de su descriptor.")
    ap.add_argument("module", help="ruta del modulo, p. ej. /data/var/www/html/napo/custom/takeposext")
    ap.add_argument("-o", "--out", default=Path(__file__).resolve().parent.parent, help="carpeta de salida (por defecto la raiz del repo)")
    args = ap.parse_args()

    mod = Path(args.module).expanduser().resolve()
    if not mod.is_dir():
        fail(f"{mod} no es una carpeta")
    out = Path(args.out).expanduser().resolve()
    out.mkdir(parents=True, exist_ok=True)

    name = mod.name
    desc = descriptor(mod)
    version, name = read_version(mod, desc, name)

    target = out / f"module_{name}-{version}.zip"
    # Cualquier module_*.zip anterior estorba (incluido uno con otra version).
    for old in sorted(out.glob("module_*.zip")):
        old.unlink()
        print(f"borrado {old.name}")

    count, size = build(mod, name, target)
    md5 = hashlib.md5(target.read_bytes()).hexdigest()
    print(f"{desc.relative_to(mod)}: version '{version}'")
    print(f"{target} ({count} ficheros, {size} B, md5 {md5})")


if __name__ == "__main__":
    main()
