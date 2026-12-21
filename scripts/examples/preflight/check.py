"""Check the supplied simulated powertrain signal before a measurement."""
import canexus


@canexus.on_signal("Speed", channel="CAN1", can_id=0x123)
def check_speed(signal, frame):
    assert 0 <= signal["physical"] <= 120, f"Speed out of range: {signal}"
    canexus.write(f"Speed = {signal['physical']} {signal['unit']}")


canexus.run()
