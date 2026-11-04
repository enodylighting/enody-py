import pytest

from enody import Configuration


def test_blackbody_configuration_reads_back_its_temperature():
    configuration = Configuration.blackbody(2700.0)

    assert configuration.cct == pytest.approx(2700.0)
    assert configuration.chromaticity is None


def test_chromatic_configuration_reads_back_its_coordinate():
    chromaticity = Configuration.chromatic(0.3127, 0.329).chromaticity

    assert chromaticity.x == pytest.approx(0.3127)
    assert chromaticity.y == pytest.approx(0.329)
    assert Configuration.chromatic(0.3127, 0.329).cct is None


@pytest.mark.parametrize("make", [Configuration.flux, Configuration.manual, Configuration.spectral])
def test_configuration_without_a_colour_reads_back_none(make):
    assert make().cct is None
    assert make().chromaticity is None
