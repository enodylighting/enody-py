import pytest

from enody import Emitter, Fixture, Source


@pytest.mark.parametrize(
    "resource, kind",
    [(Fixture("fixture", []), "fixture"), (Source("source", []), "source"), (Emitter("emitter", None), "emitter")],
)
def test_state_requires_device_backing(resource, kind):
    with pytest.raises(RuntimeError, match=f"state requires a device-backed {kind}"):
        resource.state()


def test_state_delegates_to_native_resources():
    class Remote:
        def state(self):
            return "current state"

    assert Fixture("fixture", [], remote_fixture=Remote()).state() == "current state"
    assert Source("source", [], remote_source=Remote()).state() == "current state"
    assert Emitter("emitter", None, remote_emitter=Remote()).state() == "current state"
