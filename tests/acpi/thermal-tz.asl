/* Test SSDT for the acpitz provider (lane acpitz): `iasl tests/acpi/thermal-tz.asl`, then
 * `run-qemu.sh x86_64 -d "-acpitable file=tests/acpi/thermal-tz.aml"` (q35).
 * TZ00: 45.0 C, critical 100 C, passive 90 C, _TZP 5 s.
 * TZ01: _TMP is a 32-bit read of an unassigned SystemIO port (QEMU answers 0xffffffff = no reading), _CRT 0 (ignored). */
DefinitionBlock ("", "SSDT", 2, "LEANDR", "THERMTZ", 1)
{
    Scope (\_SB)
    {
        ThermalZone (TZ00)
        {
            Method (_TMP, 0, NotSerialized) { Return (3182) }
            Method (_CRT, 0, NotSerialized) { Return (3732) }
            Method (_PSV, 0, NotSerialized) { Return (3632) }
            Name (_TZP, 50)
        }

        OperationRegion (TZIO, SystemIO, 0x5F10, 0x04)
        Field (TZIO, DWordAcc, NoLock, Preserve) { TZB, 32 }

        ThermalZone (TZ01)
        {
            Method (_TMP, 0, NotSerialized) { Return (TZB) }
            Method (_CRT, 0, NotSerialized) { Return (0) }
            Name (_TZP, 0)
        }
    }
}
