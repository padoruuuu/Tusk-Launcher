import asyncio, os, sys
from dbus_next.aio import MessageBus
from dbus_next.service import ServiceInterface, method, dbus_property, signal
from dbus_next import Variant, PropertyAccess

class Item(ServiceInterface):
    def __init__(self, id_, icon):
        super().__init__('org.kde.StatusNotifierItem'); self._id = id_; self._icon = icon
    @dbus_property(access=PropertyAccess.READ)
    def Id(self) -> 's': return self._id
    @dbus_property(access=PropertyAccess.READ)
    def Category(self) -> 's': return 'ApplicationStatus'
    @dbus_property(access=PropertyAccess.READ)
    def Status(self) -> 's': return 'Active'
    @dbus_property(access=PropertyAccess.READ)
    def Title(self) -> 's': return 'T-' + self._id
    @dbus_property(access=PropertyAccess.READ)
    def IconName(self) -> 's': return self._icon
    @dbus_property(access=PropertyAccess.READ)
    def IconThemePath(self) -> 's': return ''
    @dbus_property(access=PropertyAccess.READ)
    def IconPixmap(self) -> 'a(iiay)': return [[2, 2, bytes([255,255,0,0]*4)]]
    @dbus_property(access=PropertyAccess.READ)
    def ItemIsMenu(self) -> 'b': return False
    @dbus_property(access=PropertyAccess.READ)
    def Menu(self) -> 'o': return '/'
    @signal()
    def NewIcon(self): return None
    @method()
    def Activate(self, x: 'i', y: 'i'): pass

async def main():
    mode, id_ = sys.argv[1], sys.argv[2]
    bus = await MessageBus().connect()
    item = Item(id_, 'icon-a')
    async def register(service):
        intro = await bus.introspect('org.kde.StatusNotifierWatcher', '/StatusNotifierWatcher')
        w = bus.get_proxy_object('org.kde.StatusNotifierWatcher', '/StatusNotifierWatcher', intro)
        await w.get_interface('org.kde.StatusNotifierWatcher').call_register_status_notifier_item(service)
    if mode == 'wellknown':
        name = f'org.kde.StatusNotifierItem-{os.getpid()}-1'
        await bus.request_name(name); bus.export('/StatusNotifierItem', item)
        await asyncio.sleep(1.0); await register(name)
    elif mode == 'path':
        path = '/org/ayatana/NotificationItem/' + id_
        bus.export(path, item); await register(path)
    elif mode == 'late':      # registers first, exports 2s later
        name = f'org.kde.StatusNotifierItem-{os.getpid()}-1'
        await bus.request_name(name); await register(name)
        await asyncio.sleep(2.0); bus.export('/StatusNotifierItem', item)
    elif mode == 'unregistered':   # never calls Register
        bus.export('/StatusNotifierItem', item)
    elif mode == 'emit':
        name = f'org.kde.StatusNotifierItem-{os.getpid()}-1'
        await bus.request_name(name); bus.export('/StatusNotifierItem', item)
        await register(name); await asyncio.sleep(2.5)
        item._icon = 'icon-b'; item.NewIcon()
    await asyncio.Event().wait()
asyncio.run(main())
