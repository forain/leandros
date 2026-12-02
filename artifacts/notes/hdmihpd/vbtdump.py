import struct,sys
d=open(sys.argv[1],'rb').read()
o=d.find(b'$VBT'); h=d[o:]
bdb_off=struct.unpack_from('<I',h,0x1c)[0]
b=h[bdb_off:]
ver=struct.unpack_from('<H',b,0x10)[0]
print('bdb version',ver)
p=bdb_off+0x1f if False else 0
# block list
hs=struct.unpack_from('<H',b,0x12)[0]
i=hs
while i<len(b)-3:
    bid=b[i]; sz=struct.unpack_from('<H',b,i+1)[0]
    if bid==2:
        blk=b[i+3:i+3+sz]
        dsz=blk[4]; print('child size',dsz)
        for k in range(5,len(blk)-dsz+1,dsz):
            c=blk[k:k+dsz]
            dt=struct.unpack_from('<H',c,2)[0]
            if dt==0: continue
            # layout: handle(2) device_type(2) device_id(10) addin_offset(2) dvo_port(1) i2c_pin(1) slave(1) dvo2_port(1) i2c2 slave2 ... 
            dvo=c[0x16]; i2c=c[0x17]; ddc=c[0x1c] if dsz>0x1c else None
            print('type 0x%04x dvo_port=%d i2c_pin=0x%02x aux=0x%02x hpd_inv/flags: %s'%(dt,dvo,i2c,c[0x1e] if dsz>0x1e else 0,c.hex()))
    i+=3+sz
