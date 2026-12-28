#!/usr/bin/env python3
"""为 Windows streamer（含锁屏 SYSTEM 模式）的发布元数据生成或校验 Ed25519 签名。

私钥只在本机离线保存，不进入仓库或生产服务器；网关清单仅发布公钥与签名。
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import sys
from pathlib import Path

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import (
    Ed25519PrivateKey,
    Ed25519PublicKey,
)

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
DPAPI_MAGIC = b"OAR-ED25519-DPAPI-v1\n"


def signing_message(version: str, sha256: str, protocol: int) -> bytes:
    """与 streamer SYSTEM broker 的校验消息保持逐字节一致。"""
    if not version or "|" in version:
        raise ValueError("版本号不能为空或包含竖线")
    if not SHA256_RE.fullmatch(sha256):
        raise ValueError("sha256 必须是 64 位小写十六进制")
    if protocol <= 0:
        raise ValueError("protocol 必须是正整数")
    return f"v1|{version}|{sha256}|{protocol}".encode("ascii")


def public_key_b64(key: Ed25519PrivateKey | Ed25519PublicKey) -> str:
    public = key.public_key() if isinstance(key, Ed25519PrivateKey) else key
    raw = public.public_bytes(
        encoding=serialization.Encoding.Raw,
        format=serialization.PublicFormat.Raw,
    )
    return base64.b64encode(raw).decode("ascii")


def load_private_key(path: Path) -> Ed25519PrivateKey:
    data = path.read_bytes()
    if data.startswith(DPAPI_MAGIC):
        try:
            import win32crypt
        except ImportError as exc:
            raise ValueError("读取 DPAPI 私钥需要 pywin32") from exc
        try:
            raw = win32crypt.CryptUnprotectData(
                data[len(DPAPI_MAGIC):], None, None, None, 0
            )[1]
        except Exception as exc:
            raise ValueError(f"DPAPI 私钥解密失败：{exc}") from exc
        if len(raw) != 32:
            raise ValueError("DPAPI 私钥长度无效")
        return Ed25519PrivateKey.from_private_bytes(raw)
    key = serialization.load_pem_private_key(data, password=None)
    if not isinstance(key, Ed25519PrivateKey):
        raise ValueError("私钥不是 Ed25519 密钥")
    return key


def sign_metadata(
    key: Ed25519PrivateKey,
    version: str,
    sha256: str,
    protocol: int = 1,
) -> dict[str, object]:
    message = signing_message(version, sha256, protocol)
    signature = key.sign(message)
    # 输出前先自校验，避免把错误格式写入发布清单。
    key.public_key().verify(signature, message)
    return {
        "version": version,
        "sha256": sha256,
        "protocol": protocol,
        "signature": base64.b64encode(signature).decode("ascii"),
        "public_key": public_key_b64(key),
    }


def verify_metadata(
    public_key: str,
    signature: str,
    version: str,
    sha256: str,
    protocol: int = 1,
) -> None:
    message = signing_message(version, sha256, protocol)
    try:
        pub_raw = base64.b64decode(public_key, validate=True)
        sig_raw = base64.b64decode(signature, validate=True)
    except (ValueError, TypeError) as exc:
        raise ValueError("公钥或签名不是有效的 base64") from exc
    if len(pub_raw) != 32:
        raise ValueError("Ed25519 公钥必须为 32 字节")
    if len(sig_raw) != 64:
        raise ValueError("Ed25519 签名必须为 64 字节")
    try:
        verifier = Ed25519PublicKey.from_public_bytes(pub_raw)
    except ValueError as exc:
        raise ValueError("Ed25519 公钥格式无效") from exc
    try:
        verifier.verify(sig_raw, message)
    except InvalidSignature as exc:
        raise ValueError("签名与元数据不匹配") from exc


def generate_private_key(path: Path, use_dpapi: bool | None = None) -> str:
    if path.exists():
        raise FileExistsError(f"私钥文件已存在，拒绝覆盖：{path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    key = Ed25519PrivateKey.generate()
    if use_dpapi is None:
        # Windows 默认用 DPAPI；其他平台没有该机制，保持显式 PEM 行为。
        use_dpapi = os.name == "nt"
    if use_dpapi:
        try:
            import win32crypt
        except ImportError as exc:
            raise ValueError("生成 DPAPI 私钥需要 pywin32") from exc
        raw = key.private_bytes(
            encoding=serialization.Encoding.Raw,
            format=serialization.PrivateFormat.Raw,
            encryption_algorithm=serialization.NoEncryption(),
        )
        blob = win32crypt.CryptProtectData(
            raw, "OAR streamer Ed25519 signing key", None, None, None, 0
        )
        payload = DPAPI_MAGIC + blob
    else:
        payload = key.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.PKCS8,
            encryption_algorithm=serialization.NoEncryption(),
        )
    with path.open("xb") as handle:
        handle.write(payload)
    try:
        path.chmod(0o600)
    except OSError:
        pass
    return public_key_b64(key)


def compute_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    keygen = sub.add_parser("keygen", help="生成新的 Ed25519 私钥")
    keygen.add_argument("--private-key", type=Path, required=True)
    keygen_mode = keygen.add_mutually_exclusive_group()
    keygen_mode.add_argument(
        "--dpapi",
        action="store_true",
        help="兼容旧命令；Windows 上默认已使用当前用户的 DPAPI 加密",
    )
    keygen_mode.add_argument(
        "--plain-pem",
        action="store_true",
        help="显式生成不加密 PEM 私钥（仅用于隔离测试环境）",
    )

    sign = sub.add_parser("sign", help="签名 streamer 发布元数据")
    sign.add_argument("--private-key", type=Path, required=True)
    sign.add_argument("--version", required=True)
    target = sign.add_mutually_exclusive_group(required=True)
    target.add_argument("--sha256")
    target.add_argument("--exe", type=Path)
    sign.add_argument("--protocol", type=int, default=1)
    sign.add_argument(
        "--vendor-dir",
        type=Path,
        help="可选：写入 streamer.sig 与 streamer.pub 供网关镜像使用",
    )

    verify = sub.add_parser("verify", help="校验 streamer 发布元数据签名")
    verify.add_argument("--public-key", required=True)
    verify.add_argument("--signature", required=True)
    verify.add_argument("--version", required=True)
    verify.add_argument("--sha256", required=True)
    verify.add_argument("--protocol", type=int, default=1)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "keygen":
        use_dpapi = args.dpapi or (not args.plain_pem and os.name == "nt")
        public_key = generate_private_key(args.private_key, use_dpapi=use_dpapi)
        print(json.dumps({"public_key": public_key}, ensure_ascii=False))
        return 0
    if args.command == "verify":
        verify_metadata(
            args.public_key,
            args.signature,
            args.version,
            args.sha256,
            args.protocol,
        )
        print("signature ok")
        return 0

    sha256 = (
        args.sha256.lower()
        if args.sha256
        else compute_sha256(args.exe)
    )
    result = sign_metadata(
        load_private_key(args.private_key),
        args.version,
        sha256,
        args.protocol,
    )
    if args.vendor_dir:
        args.vendor_dir.mkdir(parents=True, exist_ok=True)
        (args.vendor_dir / "streamer.sig").write_text(
            str(result["signature"]), encoding="ascii"
        )
        (args.vendor_dir / "streamer.pub").write_text(
            str(result["public_key"]), encoding="ascii"
        )
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, FileExistsError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(1)
