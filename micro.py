"""Ouvre brièvement le micro depuis la fenêtre Qt pour déclencher la demande d'autorisation."""
import ctypes
import os
import sys


class Spec(ctypes.Structure):
    _fields_ = [("format", ctypes.c_int), ("rate", ctypes.c_uint32), ("channels", ctypes.c_uint8)]


def ask():
    pa = ctypes.CDLL("libpulse-simple.so.0")
    pa.pa_simple_new.restype = ctypes.c_void_p
    pa.pa_simple_free.argtypes = [ctypes.c_void_p]
    spec = Spec(3, 16000, 1)  # S16LE, 16 kHz, mono
    err = ctypes.c_int(0)
    for _ in range(4):  # 4 x 30 s pour répondre
        mic = pa.pa_simple_new(None, b"UTmail", 2, None, b"autorisation",
                               ctypes.byref(spec), None, None, ctypes.byref(err))
        if mic:
            pa.pa_simple_free(mic)
            data = os.environ.get("XDG_DATA_HOME") or os.path.expanduser("~/.local/share")
            package = os.environ.get("APP_ID", "utmail.durand").split("_")[0]
            os.makedirs(os.path.join(data, package), exist_ok=True)
            open(os.path.join(data, package, "micro_ok"), "w").close()
            return True
        print("[DICTEE] autorisation : code", err.value, file=sys.stderr, flush=True)
        if err.value != 8:  # 8 = délai dépassé, on réessaie
            break
    return False
