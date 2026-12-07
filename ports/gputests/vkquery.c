/* vkquery - Vulkan timestamp-query smoke test (the v3dv CPU queue: DRM_IOCTL_V3D_SUBMIT_CPU).
 *
 * On the chosen device: a TIMESTAMP query pool, then in one command buffer
 *   vkCmdResetQueryPool            -> reset-timestamp CPU job
 *   vkCmdWriteTimestamp x2         -> timestamp-query CPU jobs, a fill in between
 *   vkCmdCopyQueryPoolResults      -> copy-timestamp CPU job (64-bit | WAIT | WITH_AVAILABILITY)
 * submits it, waits on a fence, and checks the copied values: both available, t0 != 0,
 * t1 >= t0. Then vkGetQueryPoolResults on the host (also 64-bit | WAIT) must agree, and a second
 * command-buffer reset must make a no-WAIT get return VK_NOT_READY. One greppable line:
 *   vkquery PASS dev=<deviceName> t0=<n> t1=<n> avail=1,1
 *   vkquery FAIL <reason> ...
 * Usage: vkquery [--want <substring of deviceName>]
 */
#include <stdio.h>
#include <string.h>
#include <vulkan/vulkan.h>

#define NQ 2u

static int fail(const char *why, VkResult r, const char *dev)
{
	printf("vkquery FAIL %s r=%d dev=%s\n", why, (int)r, dev ? dev : "-");
	return 1;
}

int main(int argc, char **argv)
{
	const char *want = NULL;
	for (int i = 1; i < argc; i++)
		if (!strcmp(argv[i], "--want") && i + 1 < argc) want = argv[++i];
	VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
		.pApplicationName = "vkquery", .apiVersion = VK_API_VERSION_1_1 };
	VkInstanceCreateInfo ici = { .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app };
	VkInstance inst;
	VkResult r = vkCreateInstance(&ici, NULL, &inst);
	if (r) return fail("vkCreateInstance", r, NULL);
	uint32_t n = 0;
	r = vkEnumeratePhysicalDevices(inst, &n, NULL);
	if (r || !n) return fail("no-physical-device", r, NULL);
	VkPhysicalDevice pds[8];
	if (n > 8) n = 8;
	vkEnumeratePhysicalDevices(inst, &n, pds);
	int pick = -1;
	VkPhysicalDeviceProperties props[8];
	for (uint32_t i = 0; i < n; i++) {
		vkGetPhysicalDeviceProperties(pds[i], &props[i]);
		if (pick < 0 && (!want || strstr(props[i].deviceName, want))) pick = (int)i;
	}
	if (pick < 0) return fail("wanted-device-absent", VK_SUCCESS, want);
	VkPhysicalDevice pd = pds[pick];
	char dev[128];
	snprintf(dev, sizeof dev, "%s", props[pick].deviceName);
	for (char *p = dev; *p; p++) if (*p == ' ') *p = '_';

	uint32_t qn = 0;
	vkGetPhysicalDeviceQueueFamilyProperties(pd, &qn, NULL);
	VkQueueFamilyProperties qf[8];
	if (qn > 8) qn = 8;
	vkGetPhysicalDeviceQueueFamilyProperties(pd, &qn, qf);
	int fam = -1;
	for (uint32_t i = 0; i < qn && fam < 0; i++)
		if ((qf[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) && qf[i].timestampValidBits) fam = (int)i;
	if (fam < 0) return fail("no-timestamp-queue-family", VK_SUCCESS, dev);
	float prio = 1.0f;
	VkDeviceQueueCreateInfo qci = { .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
		.queueFamilyIndex = (uint32_t)fam, .queueCount = 1, .pQueuePriorities = &prio };
	VkDeviceCreateInfo dci = { .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
		.queueCreateInfoCount = 1, .pQueueCreateInfos = &qci };
	VkDevice d;
	if ((r = vkCreateDevice(pd, &dci, NULL, &d))) return fail("vkCreateDevice", r, dev);
	VkQueue q;
	vkGetDeviceQueue(d, (uint32_t)fam, 0, &q);

	VkQueryPoolCreateInfo qpi = { .sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
		.queryType = VK_QUERY_TYPE_TIMESTAMP, .queryCount = NQ };
	VkQueryPool qp;
	if ((r = vkCreateQueryPool(d, &qpi, NULL, &qp))) return fail("vkCreateQueryPool", r, dev);

	/* Destination: 2 queries x { value, availability } as u64, host visible. */
	VkBufferCreateInfo bci = { .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = 4096,
		.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT, .sharingMode = VK_SHARING_MODE_EXCLUSIVE };
	VkBuffer buf;
	if ((r = vkCreateBuffer(d, &bci, NULL, &buf))) return fail("vkCreateBuffer", r, dev);
	VkMemoryRequirements mr;
	vkGetBufferMemoryRequirements(d, buf, &mr);
	VkPhysicalDeviceMemoryProperties mp;
	vkGetPhysicalDeviceMemoryProperties(pd, &mp);
	uint32_t mt = UINT32_MAX;
	const VkMemoryPropertyFlags need = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
	for (uint32_t i = 0; i < mp.memoryTypeCount && mt == UINT32_MAX; i++)
		if ((mr.memoryTypeBits & (1u << i)) && (mp.memoryTypes[i].propertyFlags & need) == need) mt = i;
	if (mt == UINT32_MAX) return fail("no-host-visible-memory", VK_SUCCESS, dev);
	VkMemoryAllocateInfo mai = { .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
		.allocationSize = mr.size, .memoryTypeIndex = mt };
	VkDeviceMemory mem;
	if ((r = vkAllocateMemory(d, &mai, NULL, &mem))) return fail("vkAllocateMemory", r, dev);
	vkBindBufferMemory(d, buf, mem, 0);
	uint64_t *map;
	if ((r = vkMapMemory(d, mem, 0, 4096, 0, (void **)&map))) return fail("vkMapMemory", r, dev);
	memset(map, 0xEE, 4096);

	VkCommandPoolCreateInfo pci = { .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = (uint32_t)fam };
	VkCommandPool pool;
	if ((r = vkCreateCommandPool(d, &pci, NULL, &pool))) return fail("vkCreateCommandPool", r, dev);
	VkCommandBufferAllocateInfo cai = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
		.commandPool = pool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1 };
	VkCommandBuffer cb;
	if ((r = vkAllocateCommandBuffers(d, &cai, &cb))) return fail("vkAllocateCommandBuffers", r, dev);
	VkCommandBufferBeginInfo cbi = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
		.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };
	vkBeginCommandBuffer(cb, &cbi);
	vkCmdResetQueryPool(cb, qp, 0, NQ);
	vkCmdWriteTimestamp(cb, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, qp, 0);
	vkCmdFillBuffer(cb, buf, 1024, 1024, 0x5EED0F11u);
	vkCmdWriteTimestamp(cb, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, qp, 1);
	vkCmdCopyQueryPoolResults(cb, qp, 0, NQ, buf, 0, 16,
		VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT | VK_QUERY_RESULT_WITH_AVAILABILITY_BIT);
	VkMemoryBarrier mb = { .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
		.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT, .dstAccessMask = VK_ACCESS_HOST_READ_BIT };
	vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &mb, 0, NULL, 0, NULL);
	if ((r = vkEndCommandBuffer(cb))) return fail("vkEndCommandBuffer", r, dev);
	VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
	VkFence fence;
	vkCreateFence(d, &fci, NULL, &fence);
	VkSubmitInfo si = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb };
	if ((r = vkQueueSubmit(q, 1, &si, fence))) return fail("vkQueueSubmit", r, dev);
	if ((r = vkWaitForFences(d, 1, &fence, VK_TRUE, 5000000000ull))) return fail("vkWaitForFences", r, dev);

	uint64_t t0 = map[0], a0 = map[1], t1 = map[2], a1 = map[3];
	if (a0 != 1 || a1 != 1) {
		printf("vkquery FAIL copied-availability a0=%llu a1=%llu dev=%s\n", (unsigned long long)a0, (unsigned long long)a1, dev);
		return 1;
	}
	if (t0 == 0 || t1 < t0) {
		printf("vkquery FAIL copied-values t0=%llu t1=%llu dev=%s\n", (unsigned long long)t0, (unsigned long long)t1, dev);
		return 1;
	}
	/* The fill between the two timestamps must have landed too. */
	uint32_t *w = (uint32_t *)map;
	if (w[1024 / 4] != 0x5EED0F11u || w[(2048 - 4) / 4] != 0x5EED0F11u) return fail("fill-between-timestamps", VK_SUCCESS, dev);

	uint64_t host[NQ * 2] = { 0 };
	r = vkGetQueryPoolResults(d, qp, 0, NQ, sizeof host, host, 16,
		VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT | VK_QUERY_RESULT_WITH_AVAILABILITY_BIT);
	if (r) return fail("vkGetQueryPoolResults", r, dev);
	if (host[0] != t0 || host[2] != t1 || host[1] != 1 || host[3] != 1) {
		printf("vkquery FAIL host-vs-copy host=%llu,%llu copy=%llu,%llu dev=%s\n", (unsigned long long)host[0],
		       (unsigned long long)host[2], (unsigned long long)t0, (unsigned long long)t1, dev);
		return 1;
	}

	/* Reset on the GPU timeline (reset-timestamp CPU job), then a poll must say "not ready"
	 * (the availability syncobj fences are dropped). */
	VkCommandBuffer cb2;
	if ((r = vkAllocateCommandBuffers(d, &cai, &cb2))) return fail("vkAllocateCommandBuffers2", r, dev);
	vkBeginCommandBuffer(cb2, &cbi);
	vkCmdResetQueryPool(cb2, qp, 0, NQ);
	if ((r = vkEndCommandBuffer(cb2))) return fail("vkEndCommandBuffer2", r, dev);
	vkResetFences(d, 1, &fence);
	VkSubmitInfo si2 = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb2 };
	if ((r = vkQueueSubmit(q, 1, &si2, fence))) return fail("vkQueueSubmit2", r, dev);
	if ((r = vkWaitForFences(d, 1, &fence, VK_TRUE, 5000000000ull))) return fail("vkWaitForFences2", r, dev);
	r = vkGetQueryPoolResults(d, qp, 0, NQ, sizeof host, host, 16,
		VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WITH_AVAILABILITY_BIT);
	if (r != VK_NOT_READY) return fail("poll-after-reset-not-not-ready", r, dev);

	printf("vkquery PASS dev=%s t0=%llu t1=%llu avail=1,1\n", dev, (unsigned long long)t0, (unsigned long long)t1);
	vkDestroyFence(d, fence, NULL);
	vkDestroyCommandPool(d, pool, NULL);
	vkDestroyQueryPool(d, qp, NULL);
	vkUnmapMemory(d, mem);
	vkFreeMemory(d, mem, NULL);
	vkDestroyBuffer(d, buf, NULL);
	vkDestroyDevice(d, NULL);
	vkDestroyInstance(inst, NULL);
	return 0;
}
