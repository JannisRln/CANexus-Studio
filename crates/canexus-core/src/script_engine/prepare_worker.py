"""Authorized initialization and activation barrier for a prepared CPython worker."""
import hashlib
import traceback

_MAX_SOURCE = 1024 * 1024
_MAX_HOOKS = 32


def _prepare():
    hooks = {"prepare": [], "warmup": [], "start": []}
    frozen = False

    def register(kind, function):
        if frozen:
            raise RuntimeError("measurement hooks are frozen after preparation")
        if not callable(function) or len(hooks[kind]) >= _MAX_HOOKS:
            raise ValueError("invalid or excessive measurement hooks")
        _EventRegistry._validate_handler(function)
        hooks[kind].append(function)
        return function

    measurement = types.ModuleType("canexus.measurement")
    measurement.on_prepare = lambda function: register("prepare", function)
    measurement.on_warmup = lambda function: register("warmup", function)
    measurement.on_start = lambda function: register("start", function)
    sdk.measurement = measurement
    sys.modules[measurement.__name__] = measurement
    try:
        plan = _call("prepare_plan", {})
        with open(script, "rb") as source:
            data = source.read(_MAX_SOURCE + 1)
        if len(data) > _MAX_SOURCE:
            raise ValueError("script exceeds 1 MiB")
        digest = hashlib.sha256(data).hexdigest()
        if digest != plan["source_sha256"]:
            raise RuntimeError("source changed before compilation")
        code = compile(data, script, "exec", dont_inherit=True, optimize=0)
        sys.path.insert(0, os.path.dirname(script))
        module = types.ModuleType("__canexus_prepared__")
        module.__file__ = script
        sys.modules[module.__name__] = module
        exec(code, module.__dict__)
        for hook in tuple(hooks["prepare"]):
            _EventRegistry._invoke(hook)
        if plan["warmup"]:
            for hook in tuple(hooks["warmup"]):
                _EventRegistry._invoke(hook)
        frozen = True
        _call("prepare_ready", {
            "source_sha256": digest,
            "runtime": {
                "implementation": sys.implementation.name,
                "version": sys.version.splitlines()[0][:128],
                "cache_tag": sys.implementation.cache_tag or "",
                "platform": sys.platform,
            },
        })
    except BaseException as error:
        detail = "".join(traceback.format_exception(error, limit=8))
        detail += f"Script: {os.path.basename(script)[:128]}"
        detail = detail.encode("utf-8", errors="replace")[-512:].decode(
            "utf-8", errors="ignore"
        )
        _call("prepare_failed", {"detail": detail})
        raise
    # The host installed the exact session binding before replying to Ready.
    # No application-controlled compile/import/startup occurs after the barrier.
    for hook in tuple(hooks["start"]):
        _EventRegistry._invoke(hook)


_prepare()
