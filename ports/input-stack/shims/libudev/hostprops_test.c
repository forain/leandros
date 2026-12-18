/* Host test: uevent properties the udev crate / smithay read off a monitor event.
 *   cc -o /tmp/hostprops_test hostprops_test.c && /tmp/hostprops_test */
#include "libudev.c"

static int fails;
#define CHECK(c) do { if (!(c)) { printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #c); fails++; } } while (0)

static const char *plist(struct udev_device *d, const char *k) {
	for (struct udev_list_entry *e = udev_device_get_properties_list_entry(d); e; e = udev_list_entry_get_next(e))
		if (strcmp(udev_list_entry_get_name(e), k) == 0) return udev_list_entry_get_value(e);
	return NULL;
}

int main(void) {
	struct udev *u = udev_new();
	struct dyn_desc *own = NULL;
	const struct dev_desc *cd = desc_by_syspath("/sys/class/drm/card0", &own);
	CHECK(cd != NULL);
	struct udev_device *d = device_wrap(u, cd, own);
	CHECK(d != NULL);
	/* a static (enumerated) device has no ACTION/SEQNUM */
	CHECK(udev_device_get_property_value(d, "ACTION") == NULL);
	CHECK(udev_device_get_action(d) == NULL);
	snprintf(d->action, sizeof d->action, "%s", "change");
	d->seqnum = ++g_mon_seq;
	CHECK(strcmp(udev_device_get_action(d), "change") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "ACTION"), "change") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "SEQNUM"), "1") == 0);
	CHECK(udev_device_get_seqnum(d) == 1);
	CHECK(strcmp(udev_device_get_property_value(d, "SUBSYSTEM"), "drm") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "DEVNAME"), "/dev/dri/card0") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "DEVPATH"), "/class/drm/card0") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "HOTPLUG"), "1") == 0);
	CHECK(strcmp(udev_device_get_property_value(d, "MAJOR"), "226") == 0);
	CHECK(udev_device_get_property_value(d, "DEVTYPE") == NULL);
	CHECK(udev_device_get_devnum(d) == makedev(226, 0));
	/* the property list enumeration carries the same keys */
	CHECK(plist(d, "ACTION") && strcmp(plist(d, "ACTION"), "change") == 0);
	CHECK(plist(d, "SEQNUM") && strcmp(plist(d, "SEQNUM"), "1") == 0);
	CHECK(plist(d, "SUBSYSTEM") && strcmp(plist(d, "SUBSYSTEM"), "drm") == 0);
	CHECK(plist(d, "HOTPLUG") && strcmp(plist(d, "HOTPLUG"), "1") == 0);
	CHECK(plist(d, "DEVNAME") != NULL);
	CHECK(plist(d, "ID_SEAT") && strcmp(plist(d, "ID_SEAT"), "seat0") == 0);
	/* a non-drm or add event has no HOTPLUG */
	snprintf(d->action, sizeof d->action, "%s", "add");
	CHECK(udev_device_get_property_value(d, "HOTPLUG") == NULL);
	printf(fails ? "hostprops FAIL\n" : "hostprops PASS\n");
	return fails != 0;
}
