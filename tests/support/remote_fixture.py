
import os, sys, socket, threading, time, logging, stat
logging.disable(logging.CRITICAL)
protocol, root = sys.argv[1:]
bind_host = '::1' if protocol.endswith('-ipv6') else '127.0.0.1'
protocol = protocol.removesuffix('-ipv6')
if protocol in ('ftp', 'ftps', 'ftp-euc-kr', 'ftps-euc-kr'):
    from pyftpdlib.authorizers import DummyAuthorizer
    from pyftpdlib.handlers import FTPHandler, TLS_FTPHandler
    from pyftpdlib.servers import FTPServer
    if os.environ.get('NDR_FIXTURE_TRACE'):
        from pyftpdlib.log import config_logging
        logging.disable(logging.NOTSET); config_logging(level=logging.DEBUG)
    handler = FTPHandler
    if protocol.startswith('ftps'):
        import datetime, ipaddress
        from cryptography import x509
        from cryptography.x509.oid import NameOID
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import rsa
        key = rsa.generate_private_key(public_exponent=65537,key_size=2048)
        subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME,'localhost')])
        cert = x509.CertificateBuilder().subject_name(subject).issuer_name(subject).public_key(key.public_key()).serial_number(x509.random_serial_number()).not_valid_before(datetime.datetime.now(datetime.timezone.utc)-datetime.timedelta(days=1)).not_valid_after(datetime.datetime.now(datetime.timezone.utc)+datetime.timedelta(days=1)).add_extension(x509.SubjectAlternativeName([x509.DNSName('localhost')]),False).sign(key,hashes.SHA256())
        pem = os.path.join(root,'fixture.pem')
        open(pem,'wb').write(key.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.TraditionalOpenSSL,serialization.NoEncryption()) + cert.public_bytes(serialization.Encoding.PEM))
        open(os.path.join(root,'fixture-cert.pem'),'wb').write(cert.public_bytes(serialization.Encoding.PEM))
        handler = TLS_FTPHandler
        handler.certfile = pem
        handler.tls_control_required = True
        handler.tls_data_required = True
    if protocol.endswith('-euc-kr'): handler.encoding = 'cp949'
    auth = DummyAuthorizer()
    auth.add_user('fixture','owned-test-only',root,perm='elradfmwMT')
    handler.authorizer = auth
    from pyftpdlib.filesystems import AbstractedFS
    class LinkFS(AbstractedFS):
        def lstat(self,p):
            result = super().lstat(p)
            if os.path.basename(p) == 'virtual-link':
                values=list(result); values[0]=stat.S_IFLNK | 0o777; return os.stat_result(values)
            return result
        def readlink(self,p):
            if os.path.basename(p) == 'virtual-link': return '/link-target-sentinel'
            return super().readlink(p)
    handler.abstracted_fs = LinkFS
    base_handler = handler
    class Handler(base_handler):
        def pause_reply(self,phase):
            marker=os.path.join(root,'inject-ftp-reply-stall')
            if os.path.exists(marker):
                with open(marker) as f: requested=f.read()
                if requested == phase:
                    os.unlink(marker)
                    open(os.path.join(root,'ftp-reply-started'),'wb').close()
                    release=os.path.join(root,'ftp-reply-release')
                    end=time.monotonic()+3
                    while not os.path.exists(release) and time.monotonic()<end:
                        time.sleep(0.01)
        def respond(self,resp,*args,**kwargs):
            if resp.startswith('226'):
                channel=getattr(self,'data_channel',None)
                command=getattr(channel,'cmd',None)
                if command in ('RETR','STOR'):
                    marker=os.path.join(root,'truncate-next-transfer-reply')
                    if os.path.exists(marker):
                        os.unlink(marker)
                        self.push(resp)
                        self.close_when_done()
                        return
                    self.pause_reply(command)
            return super().respond(resp,*args,**kwargs)
        def ftp_SIZE(self,path):
            name=os.path.basename(path)
            if name.startswith('.ndr-transfer-'): self.pause_reply('temporary-size')
            if name == 'size-stall.bin': self.pause_reply('destination-size')
            return super().ftp_SIZE(path)
        def on_file_received(self,p):
            marker=os.path.join(root,'truncate-next-upload')
            if os.path.exists(marker):
                os.unlink(marker)
                with open(p,'r+b') as f: f.truncate(max(0,os.path.getsize(p)-1))
            return super().on_file_received(p)
        def ftp_PWD(self,line):
            marker=os.path.join(root,'drop-next-pwd')
            if os.path.exists(marker):
                os.unlink(marker)
                self.respond('421 Injected connection loss')
                self.close_when_done()
                return
            return super().ftp_PWD(line)
        def ftp_MLSD(self,p):
            gate=os.path.join(root,'pause-next-list')
            if os.path.exists(gate):
                open(os.path.join(root,'list-entered'),'wb').close()
                end=time.monotonic()+5
                while os.path.exists(gate) and time.monotonic()<end:
                    time.sleep(0.01)
            return super().ftp_MLSD(p)
        def ftp_MFMT(self,p,timeval):
            if os.path.exists(os.path.join(root,'reject-metadata')):
                self.respond('502 Timestamp updates are unsupported.'); return
            return super().ftp_MFMT(p,timeval)
        def ftp_RNTO(self,p):
            marker = os.path.join(root,'inject-rename-failure')
            if os.path.basename(p) == 'remote-tree' and os.path.exists(marker):
                os.unlink(marker); self._rnfr=None; self.respond('550 Injected commit failure.'); return
            return super().ftp_RNTO(p)
    handler = Handler
    server = FTPServer((bind_host,0),handler)
    print(server.socket.getsockname()[1],flush=True)
    server.serve_forever(timeout=0.05,blocking=True,handle_exit=False)
else:
    import paramiko
    import base64, hashlib
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ed25519, ec
    from paramiko import SFTPAttributes, SFTPHandle, SFTP_OK
    if protocol == 'sftp-ed25519':
        raw_key=ed25519.Ed25519PrivateKey.generate()
        key_path=os.path.join(root,'host-ed25519-key')
        open(key_path,'wb').write(raw_key.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.OpenSSH,serialization.NoEncryption()))
        key=paramiko.Ed25519Key.from_private_key_file(key_path)
    else: key = paramiko.RSAKey.generate(2048)
    open(os.path.join(root,'host-fingerprint.txt'),'w').write('SHA256:'+base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode().rstrip('='))
    allowed_keys=[]
    if protocol == 'sftp-ed25519':
        raw_user=ed25519.Ed25519PrivateKey.generate()
        user_path=os.path.join(root,'user-ed25519-key')
        open(user_path,'wb').write(raw_user.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.OpenSSH,serialization.NoEncryption()))
        allowed_keys.append(paramiko.Ed25519Key.from_private_key_file(user_path).get_base64())
        raw_user=ec.generate_private_key(ec.SECP256R1())
        for name,fmt in [('user-ecdsa-encrypted-pem',serialization.PrivateFormat.TraditionalOpenSSL),('user-ecdsa-encrypted-openssh',serialization.PrivateFormat.OpenSSH)]:
            user_path=os.path.join(root,name)
            open(user_path,'wb').write(raw_user.private_bytes(serialization.Encoding.PEM,fmt,serialization.BestAvailableEncryption(b'owned-key-passphrase')))
            allowed_keys.append(paramiko.ECDSAKey.from_private_key_file(user_path,password='owned-key-passphrase').get_base64())
    class SSH(paramiko.ServerInterface):
        def check_auth_password(self,u,p):
            with open(os.path.join(root,'auth.log'),'ab') as f: f.write(b'password-auth\n')
            return paramiko.AUTH_SUCCESSFUL if (u,p)==('fixture','owned-test-only') else paramiko.AUTH_FAILED
        def check_auth_publickey(self,u,k):
            with open(os.path.join(root,'auth.log'),'ab') as f: f.write(b'public-key-auth\n')
            return paramiko.AUTH_SUCCESSFUL if u=='fixture' and k.get_base64() in allowed_keys else paramiko.AUTH_FAILED
        def get_allowed_auths(self,u): return 'password,publickey'
        def check_channel_request(self,k,i): return paramiko.OPEN_SUCCEEDED if k=='session' else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED
    class SFTP(paramiko.SFTPServerInterface):
        def path(self,p):
            value = os.path.abspath(os.path.join(root,p.lstrip('/')))
            if os.path.commonpath((value,root)) != root: raise OSError('outside fixture')
            return value
        def canonicalize(self,p): return '/' + os.path.relpath(self.path(p),root).replace('\\','/').replace('.','',1) if p=='.' else p
        def list_folder(self,p):
            try:
                out=[]
                for name in os.listdir(self.path(p)):
                    attr = SFTPAttributes.from_stat(os.lstat(os.path.join(self.path(p),name)))
                    if name == 'virtual-link': attr.st_mode = stat.S_IFLNK | 0o777
                    attr.filename=name
                    out.append(attr)
                return out
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def stat(self,p):
            try:
                if os.path.exists(os.path.join(root,'inject-post-stat-stall')):
                    open(os.path.join(root,'post-stat-started'),'wb').close(); time.sleep(2.5)
                return SFTPAttributes.from_stat(os.stat(self.path(p)))
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def lstat(self,p):
            try:
                if os.path.basename(p) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-stat-stall')):
                    open(os.path.join(root,'commit-stat-started'),'wb').close(); time.sleep(2.5)
                if os.path.basename(p) == 'stalled-stat.bin':
                    open(os.path.join(root,'stall-stat-started'),'wb').close(); time.sleep(2.5)
                attr = SFTPAttributes.from_stat(os.lstat(self.path(p)))
                if os.path.basename(p) == 'virtual-link': attr.st_mode = stat.S_IFLNK | 0o777
                return attr
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def chattr(self,p,attr):
            try:
                if attr.st_mtime is not None and os.path.exists(os.path.join(root,'inject-post-setstat-stall')):
                    open(os.path.join(root,'post-setstat-started'),'wb').close(); time.sleep(2.5)
                if attr.st_mtime is not None and os.path.exists(os.path.join(root,'reject-metadata')): return paramiko.SFTP_OP_UNSUPPORTED
                if attr.st_mode is not None:
                    with open(os.path.join(root,'chmod.log'),'w') as f: f.write(str(attr.st_mode))
                    os.chmod(self.path(p),attr.st_mode)
                if attr.st_mtime is not None:
                    os.utime(self.path(p),(attr.st_atime if attr.st_atime is not None else attr.st_mtime,attr.st_mtime))
                return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def open(self,p,flags,attr):
            try:
                marker=os.path.join(root,'inject-upload-name-collision')
                if flags & os.O_EXCL and os.path.basename(p).startswith('.ndr-transfer-') and os.path.exists(marker):
                    os.unlink(marker)
                    with open(self.path(p),'xb') as f: f.write(b'pre-existing remote object')
                    with open(os.path.join(root,'upload-name-collision-path'),'w') as f: f.write(p)
                if os.path.basename(p) == 'stalled-open.bin' or (flags & os.O_WRONLY and os.path.exists(os.path.join(root,'inject-open-stall'))):
                    open(os.path.join(root,'stall-open-started'),'wb').close(); time.sleep(2.5)
                if os.path.basename(p) == 'virtual-link': open(os.path.join(root,'link-followed'),'wb').close()
                fd=os.open(self.path(p),flags | getattr(os,'O_BINARY',0),0o600)
                f=os.fdopen(fd,'r+b' if flags & os.O_RDWR else 'wb' if flags & os.O_WRONLY else 'rb')
                class Handle(SFTPHandle):
                    def read(self,offset,length):
                        if os.path.basename(p) == 'fail-read.bin' and offset >= 65536: return paramiko.SFTP_FAILURE
                        if os.path.basename(p) == 'slow-read.bin':
                            open(os.path.join(root,'read-started'),'wb').close(); time.sleep(0.1)
                        if os.path.basename(p) == 'stalled-read.bin':
                            open(os.path.join(root,'stall-read-started'),'wb').close(); time.sleep(2.5)
                        return super().read(offset,length)
                    def write(self,offset,data):
                        if os.path.exists(os.path.join(root,'inject-write-failure')) and offset >= 65536: return paramiko.SFTP_FAILURE
                        if os.path.exists(os.path.join(root,'inject-write-stall')):
                            open(os.path.join(root,'stall-write-started'),'wb').close(); time.sleep(2.5)
                        return super().write(offset,data)
                h=Handle(flags); h.readfile=f; h.writefile=f
                return h
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def remove(self,p):
            try: os.unlink(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def rename(self,a,b):
            try:
                marker=os.path.join(root,'inject-rename-failure')
                if os.path.basename(b) == 'remote-tree' and os.path.exists(marker):
                    os.unlink(marker); return paramiko.SFTP_FAILURE
                if os.path.basename(a) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-rename-stall')):
                    open(os.path.join(root,'commit-rename-started'),'wb').close(); time.sleep(0.4)
                if os.path.basename(b) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-replace-failure')):
                    os.unlink(os.path.join(root,'inject-commit-replace-failure')); return paramiko.SFTP_FAILURE
                if os.path.exists(self.path(b)): return paramiko.SFTP_FAILURE
                os.rename(self.path(a),self.path(b)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def mkdir(self,p,attr):
            try: os.mkdir(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def rmdir(self,p):
            try: os.rmdir(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
    def serve(sock):
        transport=paramiko.Transport(sock)
        transport.get_security_options().kex = ('diffie-hellman-group14-sha256',)
        transport.add_server_key(key)
        transport.set_subsystem_handler('sftp',paramiko.SFTPServer,SFTP)
        try:
            transport.start_server(server=SSH())
            while transport.is_active(): time.sleep(0.02)
        except Exception as e: print('SFTP fixture:',repr(e),file=sys.stderr,flush=True)
        finally: transport.close()
    listener=socket.socket()
    listener.bind(('127.0.0.1',0)); listener.listen(5)
    print(listener.getsockname()[1],flush=True)
    while True:
        sock,_=listener.accept()
        threading.Thread(target=serve,args=(sock,),daemon=True).start()
