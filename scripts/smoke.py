#!/usr/bin/env python3
"""Real CLI/MCP -> Unix socket -> QUIC -> generic worker; no GUI required."""
import base64,json,os,pathlib,socket,subprocess,sys,tempfile,time,uuid
import sqlite3,struct
binary=pathlib.Path(sys.argv[1] if len(sys.argv)>1 else 'target/debug/macrun').resolve()
fixture=pathlib.Path('tests/fixtures/mcp.py').resolve()
root=pathlib.Path(tempfile.mkdtemp(prefix='macrun-generic-',dir=os.environ.get('MACRUN_SMOKE_TMPDIR','/tmp'))).resolve()
source=root/'source';source.mkdir();allowed=root.resolve()/'allowed work';mirror=allowed/'mirror';server=root/'server';worker=root/'worker'
sock=str(root/'cli.sock')
control_sock=str(root/'control.sock')
with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as s:s.bind(('127.0.0.1',0));port=s.getsockname()[1]
(source/'macrun.toml').write_text(f'remote_root = {json.dumps(str(mirror))}\nexclude = ["ignored"]\n')
(source/'hello.txt').write_text('first');(source/'ignored').write_text('skip')
config=root/'worker.toml';config.write_text(f'[mcp.fixture]\ncommand = {json.dumps(sys.executable)}\nargs = [{json.dumps(str(fixture))}]\n')
base=[str(binary),'--socket',sock,'--workspace',str(source)]
children=[];logs=[]
transport=os.environ.get("MACRUN_TEST_TRANSPORT","quic")
def spawn(args):
 f=open(root/f'process-{len(children)}.log','w');logs.append(f)
 p=subprocess.Popen([str(binary),*args],stdout=f,stderr=f);children.append(p);return p
def cli(*args,ok=True,workspace=source,timeout=45):
 p=subprocess.run([*base[:-1],str(workspace),*args],capture_output=True,text=True,timeout=timeout)
 if ok:assert p.returncode==0,(args,p.stdout,p.stderr)
 else:assert p.returncode!=0,(args,p.stdout);return p.stderr
 return p.stdout.strip()
def call(kind,**args):return json.loads(cli('call',kind,'--args',json.dumps(args)))
def ready():
 # A hard stop leaves QUIC to detect loss before the worker can back off
 # and reconnect. Allow the idle and retry intervals to run within one deadline.
 deadline=time.monotonic()+35
 last='no status response'
 while (remaining:=deadline-time.monotonic())>0:
  for name,process in (('server',srv),('worker',wrk)):
   if process.poll() is not None:
    raise AssertionError(f'{name} exited with {process.returncode} while waiting for reconnect; logs: {root}')
  try:
   status=json.loads(cli('status',timeout=min(2,remaining)))
   if status['connected']:return
   last='server reported no connected worker'
  except (AssertionError,subprocess.TimeoutExpired,json.JSONDecodeError) as error:
   last=str(error)
  time.sleep(min(.1,max(0,deadline-time.monotonic())))
 raise AssertionError(f'worker did not reconnect within 35s: {last}; logs: {root}')
def done(task):
 for _ in range(200):
  v=call('task.get',task_id=task)
  if 'ended_at' in v:return v
  time.sleep(.05)
 raise AssertionError(('task did not finish',task))
def submit(command,**extra):return call('exec.start',command=command,cwd=str(mirror),request_id=str(uuid.uuid4()),**extra)['task_id']
def control(action,**args):
 with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as s:
  s.settimeout(10);s.connect(control_sock);body=json.dumps(dict(action=action,args=args)).encode();s.sendall(struct.pack('>I',len(body))+body)
  def exact(n):
   chunks=b''
   while len(chunks)<n:
    part=s.recv(n-len(chunks));assert part,'control socket truncated';chunks+=part
   return chunks
  result=json.loads(exact(struct.unpack('>I',exact(4))[0]));assert not isinstance(result.get('error'),str),result;return result
try:
 cli('init','--data',str(server))
 srvargs=['--socket',sock,'serve','--listen',f'127.0.0.1:{port}','--data',str(server),'--work-directory',str(root)]
 if transport in ('tcp','auto'):
  srvargs+=['--tcp-listen',f'127.0.0.1:{port}']
  if transport=='auto':srvargs[srvargs.index('--listen')+1]='127.0.0.1:0'
 srv=spawn(srvargs)
 for _ in range(60):
  if pathlib.Path(sock).exists():break
  time.sleep(.05)
 assert 'worker_offline' in cli('exec','--cwd','/tmp','true',ok=False)
 worker.mkdir()
 (worker/'safety.json').write_text(json.dumps({'restrict_paths':False,'roots':[str(root)]}))
 wrkargs=['worker','--server',(f'{transport}://' if transport!='quic' else '')+f'127.0.0.1:{port}','--cert',str(server/'cert.der'),'--token-file',str(server/'token'),'--data',str(worker),'--work-directory',str(allowed),'--config',str(config),'--control-socket',control_sock]
 wrk=spawn(wrkargs);ready()
 assert call('status')['worker']['work_directory']==str(allowed)
 assert call('status')['worker']['transport']==('quic' if transport=='quic' else 'tcp_tls')
 # Malformed IDs must return an actionable error without killing the CLI connection.
 assert 'invalid_argument' in cli('call','sync.get','--args','{"job_id":"project-name"}',ok=False)

 first=json.loads(cli('sync'));assert first['sync']['files']==2
 assert not (mirror/'ignored').exists()
 assert json.loads(cli('sync'))['sync']['bytes']==0
 (source/'hello.txt').write_text('second');cli('sync');assert (mirror/'hello.txt').read_text()=='second'
 (mirror/'generated').write_text('keep');(source/'hello.txt').unlink();cli('sync');assert not (mirror/'hello.txt').exists() and (mirror/'generated').exists()
 assert done(submit('printf "$MSG"; exit 7',env={'MSG':'中文测试'}))['result']['exit_code']==7
 # Idempotent replay, conflicting reuse rejected.
 request_id=str(uuid.uuid4());args=dict(command='echo once >> count',cwd=str(mirror),request_id=request_id)
 call('exec.start',**args);call('exec.start',**args);done(request_id);assert (mirror/'count').read_text()=='once\n'
 assert 'different operation' in cli('call','exec.start','--args',json.dumps(dict(args,command='echo wrong')),ok=False)
 task=submit('sleep 20');call('task.cancel',task_id=task);assert done(task)['status']=='cancelled'
 assert done(submit('sleep 20',timeout_seconds=1))['status']=='timed_out'
 # Arbitrary binary upload/download, > one chunk, and text offsets.
 blob=os.urandom(1400000);local=root/'binary';local.write_bytes(blob)
 cli('upload',str(local),str(mirror/'binary'));cli('download',str(mirror/'binary'),str(root/'download'))
 assert (root/'download').read_bytes()==blob
 cli('download','--resume',str(mirror/'binary'),str(root/'resumed'))
 assert (root/'resumed').read_bytes()==blob and not (root/'resumed.macrun-download').exists()
 scratch=pathlib.Path(cli('scratch','--name','review'))
 assert scratch.is_dir() and scratch.parent==root/'.macrun/scratch' and scratch.name.startswith('review-')
 (scratch/'evidence.txt').write_text('temporary')
 listed=json.loads(cli('scratch','--list'))
 assert any(item['path']==str(scratch) for item in listed['folders'])
 default_download=pathlib.Path(cli('download',str(mirror/'binary')))
 assert default_download.read_bytes()==blob and default_download.parent.parent==root/'.macrun/scratch'
 repeated=pathlib.Path(cli('download',str(mirror/'binary')))
 assert repeated!=default_download and repeated.read_bytes()==blob
 assert cli('scratch','--remove',str(scratch))==str(scratch) and not scratch.exists()
 assert cli('scratch','--remove',str(default_download.parent))==str(default_download.parent)
 assert cli('scratch','--remove',str(repeated.parent))==str(repeated.parent)
 relative=pathlib.Path(cli('download',str(mirror/'binary'),'relative-download.bin'))
 assert relative==root/'relative-download.bin' and relative.read_bytes()==blob
 assert 'path_denied' in cli('download',str(mirror/'binary'),'/tmp/macrun-outside-download',ok=False)
 assert 'path_denied' in cli('download',str(mirror/'binary'),'../outside-download',ok=False)
 assert 'explicit local path' in cli('download','--resume',str(mirror/'binary'),ok=False)
 produced=done(submit('printf generated-file > build-output',outputs=['build-output']))
 assert produced['metrics']['bytes']['declared_outputs']==len(b'generated-file')
 dashboard=control('metrics_dashboard');assert dashboard['measured']>0 and dashboard['bytes']['payload']>=len(blob)*2
 # Report sender is independent of heartbeat and acknowledges after terminal persistence.
 for _ in range(100):
  sync_records=[json.loads(p.read_text()) for p in worker.glob('tasks/*/result.json') if json.loads(p.read_text()).get('kind')=='sync']
  if any(r.get('server_metrics') for r in sync_records):break
  time.sleep(.1)
 else:raise AssertionError('server performance report was not merged on worker')
 assert any(r['metrics'].get('transport')==('quic' if transport=='quic' else 'tcp_tls') for r in sync_records)
 # One-shot sync, upload, shell output and download share an explicit managed workspace.
 ephemeral_source=source/'one-shot';ephemeral_source.mkdir()
 (ephemeral_source/'input').write_text('synced')
 ephemeral=json.loads(cli('sync','--keep-workspace',workspace=ephemeral_source))
 managed=pathlib.Path(ephemeral['workspace_root'])
 assert ephemeral['managed_workspace'] and managed.is_relative_to(allowed/'.macrun/w')
 assert not (ephemeral_source/'.macrun').exists() and (managed/'input').read_text()=='synced'
 cli('upload',str(local),str(managed/'payload'))
 held_task=call('exec.start',workspace_root=str(managed),generation=ephemeral['generation'],
                command='cat input > output; test -f payload; touch running; sleep 10')['task_id']
 for _ in range(100):
  if (managed/'running').exists():break
  time.sleep(.05)
 else:raise AssertionError('managed command did not start')
 assert 'busy' in cli('scratch','--worker','--remove',str(managed),ok=False)
 call('task.cancel',task_id=held_task)
 terminal=done(held_task)
 assert terminal['status']=='cancelled' and terminal['arguments']['cwd']==str(managed)
 received=pathlib.Path(cli('download','--keep',str(managed/'output')))
 assert received.read_text()=='synced'
 assert cli('scratch','--run','test "$PWD" = "$MACRUN_WORKSPACE"; cat output','--in',str(received.parent))=='synced'
 isolate=r"""test "$PWD" = "$MACRUN_WORKSPACE" &&
  case "$HOME" in "$PWD"/*) ;; *) exit 41 ;; esac &&
  printf private > "$HOME/evidence" && printf relative > output &&
  f=$(mktemp "$TMPDIR/probe.XXXXXXXX") && test -f "$f" &&
  case "$f" in "$TMPDIR"/*) ;; *) exit 42 ;; esac &&
  case "$TMPDIR" in "$PWD"/*) printf isolated ;; *) exit 43 ;; esac"""
 assert cli('scratch','--run',isolate)=='isolated'
 sandboxed=call('exec.start',command=isolate,env={'TMPDIR':str(root),'HOME':str(root)})
 assert done(sandboxed['task_id'])['output']['text']=='isolated'
 isolated_dir=pathlib.Path(sandboxed['managed_workspace']['path'])
 assert (isolated_dir/'output').read_text()=='relative'
 assert (isolated_dir/'.macrun/h/evidence').read_text()=='private'
 assert len(list((isolated_dir/'.macrun/t').glob('probe.*')))==1
 assert not (root/'evidence').exists()
 missing=isolated_dir/'missing'
 absent=done(call('exec.start',cwd=str(missing),command='touch unexpected')['task_id'])
 assert absent['status']=='failed' and not missing.exists() and not (allowed/'unexpected').exists()
 shared=allowed/'cache';shared.mkdir()
 cached=call('exec.start',command='printf shared > "$XDG_CACHE_HOME/cache-file"',env={'XDG_CACHE_HOME':str(shared)})
 assert done(cached['task_id'])['status']=='succeeded' and (shared/'cache-file').read_text()=='shared'
 cli('scratch','--worker','--remove',str(isolated_dir))
 cli('scratch','--worker','--remove',cached['managed_workspace']['path'])
 assert (shared/'cache-file').read_text()=='shared'
 failed_scratch=cli('scratch','--run','printf partial > debug; exit 7',ok=False)
 retained=pathlib.Path(failed_scratch.strip().rsplit(' at ',1)[1])
 assert (retained/'debug').read_text()=='partial'
 for path in (received.parent,retained):cli('scratch','--remove',str(path))
 cli('scratch','--worker','--remove',str(managed))
 assert not managed.exists() and (ephemeral_source/'input').exists() and (mirror/'generated').exists()
 cli('upload',str(local),str(managed/'payload'),ok=False)
 assert not managed.exists()
 auto_upload=pathlib.Path(cli('upload','--keep',str(local)))
 assert auto_upload.read_bytes()==blob and auto_upload.is_relative_to(allowed/'.macrun/w')
 cli('scratch','--worker','--remove',str(auto_upload.parent))
 assert not auto_upload.exists() and local.read_bytes()==blob
 default_job=json.loads(cli('exec','--output','report','printf "%s" "$MACRUN_WORKSPACE" > report; exit 7'))
 failed=done(default_job['task_id']);failed_dir=pathlib.Path(failed['managed_workspace']['path'])
 assert failed['status']=='failed' and failed['managed_workspace']['keep']
 assert failed['result']['workspace']==str(failed_dir) and (failed_dir/'report').read_text()==str(failed_dir)
 cli('scratch','--worker','--remove',str(failed_dir))
 assert 'watch requires' in cli('sync','--watch',ok=False,workspace=ephemeral_source)
 print('PASS: managed sync/upload/exec/download, active removal blocked, partial output retained, explicit collection, local shell cwd')
 # Drain an actual binary response across SIGTERM while the worker is paused.
 drain_source=mirror/'drain-source'
 drain_bytes=b'macrun-download-drain'*250000
 drain_source.write_bytes(drain_bytes)
 control('pause',paused=True)
 assert 'paused' in cli('exec','--cwd',str(mirror),'true',ok=False)
 with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as down:
  down.settimeout(20);down.connect(sock)
  def read_exact(size):
   chunks=bytearray()
   while len(chunks)<size:
    block=down.recv(size-len(chunks));assert block,'truncated download';chunks.extend(block)
   return bytes(chunks)
  def read_frame():return json.loads(read_exact(struct.unpack('>I',read_exact(4))[0]))
  request=json.dumps({'kind':'file.download','workspace':str(source),'args':{'path':str(drain_source)}}).encode()
  down.sendall(struct.pack('>I',len(request))+request)
  assert read_frame()['value']['size']==len(drain_bytes)
  active=call('status')
  assert active['active']['kind']=='file.download' and active['active_transfers'][0]['kind']=='file.download'
  srv.terminate()
  time.sleep(.1);assert srv.poll() is None,'server stopped before draining download'
  assert read_exact(len(drain_bytes))==drain_bytes
  assert read_frame()['value']['bytes']==len(drain_bytes)
 srv.wait(timeout=10)
 srv=spawn(srvargs);ready()
 control('pause',paused=False)
 print('PASS: paused Worker download, active transfer visible on Server, SIGTERM drains the full response')
 print('PASS: worker metrics, declared output sizes, actual transfer bytes, and server report merge')
 call('file.write',path=str(mirror/'text'),text='abcdef')
 assert call('file.read',path=str(mirror/'text'),offset=2,length=3,text=True)['text']=='cde'
 assert any(x['name']=='binary' for x in call('file.list',path=str(mirror))['entries'])
 # Persistent MCP state and image blocks.
 discovery=call('mcp.tools',server='fixture');session=discovery['session'];assert discovery['result']['tools'][0]['name']=='observe'
 def mcp(**a):return call('mcp.call',server='fixture',session=session,tool='observe',arguments=a,request_id=str(uuid.uuid4()))['task_id']
 v=done(mcp(text='中文'));assert json.loads(v['result']['result']['content'][0]['text'])['count']==1
 image=v['result']['result']['content'][1];assert image['type']=='image'
 call('file.write',path=str(mirror/'shot.png'),data=image['data']);assert call('file.image',path=str(mirror/'shot.png'))['content'][0]['data']==image['data']
 # Server loss must not cancel command or kill MCP session.
 task=submit('echo before; sleep 3; echo after; echo once >> reconnect-count')
 srv.kill();srv.wait();time.sleep(3.5);srv=spawn(srvargs);ready()
 v=done(task);assert v['status']=='succeeded' and 'after' in v['output']['text']
 assert (mirror/'reconnect-count').read_text()=='once\n'
 assert call('mcp.tools',server='fixture')['session']==session
 assert json.loads(done(mcp())['result']['result']['content'][0]['text'])['count']==2
 # Backend death invalidates session, no replay; caller must rediscover.
 assert done(mcp(crash=True))['status']=='unknown'
 assert done(mcp())['status']=='failed'
 new=call('mcp.tools',server='fixture');assert new['session']!=session;session=new['session']
 assert done(mcp(error=True))['status']=='failed'
 # Continuous sync, eventually observes changes without a build command.
 watcher=spawn(['--socket',sock,'--workspace',str(source),'sync','--watch','--interval-ms','100'])
 (source/'watched').write_text('auto')
 for _ in range(80):
  if (mirror/'watched').exists():break
  time.sleep(.1)
 assert (mirror/'watched').read_text()=='auto';watcher.terminate();watcher.wait()
 # Actual stdio MCP frontend returns images, not just path/base64 text.
 client=subprocess.Popen([*base,'mcp'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True);children.append(client)
 def rpc(method,params={}):
  client.stdin.write(json.dumps({'jsonrpc':'2.0','id':1,'method':method,'params':params})+'\n');client.stdin.flush();return json.loads(client.stdout.readline())
 assert rpc('initialize',{'protocolVersion':'2025-03-26'})['result']['capabilities']['tools']=={}
 assert any(t['name']=='workspace_scratch' for t in rpc('tools/list')['result']['tools'])
 scratch_rpc=rpc('tools/call',{'name':'workspace_scratch','arguments':{'host':'worker','action':'create','name':'mcp'}})
 scratch_path=json.loads(scratch_rpc['result']['content'][0]['text'])['path']
 assert pathlib.Path(scratch_path).is_dir()
 cli('scratch','--worker','--remove',scratch_path)
 out=rpc('tools/call',{'name':'file_image','arguments':{'path':str(mirror/'shot.png')}})
 assert any(c['type']=='image' for c in out['result']['content'])
 out=rpc('tools/call',{'name':'task_get','arguments':{'task_id':mcp()}})
 # task may still be running; poll via same MCP frontend.
 tid=json.loads(out['result']['content'][0]['text'])['task_id']
 done(tid);out=rpc('tools/call',{'name':'task_get','arguments':{'task_id':tid}})
 assert any(c['type']=='image' for c in out['result']['content'])
 client.stdin.close();client.wait(timeout=5)
 # Restart recovers an interrupted command and sweeps only expired, unheld scratch.
 def age(dir):
  old=time.time()-3*86400
  marker=dir/'.macrun-scratch.json'
  data=json.loads(marker.read_text());data['created_at']=int(old*1000)
  marker.write_text(json.dumps(data))
  for item in sorted(dir.rglob('*'),reverse=True):os.utime(item,(old,old),follow_symlinks=False)
  os.utime(dir,(old,old))
 expired_host=pathlib.Path(cli('scratch'))
 expired_worker=pathlib.Path(cli('scratch','--worker'))
 kept_worker=pathlib.Path(cli('scratch','--worker','--keep'))
 (expired_host/'output').write_text('server scratch')
 (expired_worker/'output').write_text('worker scratch')
 (kept_worker/'uncollected').write_text('keep')
 age(expired_host);age(expired_worker.parent);age(kept_worker.parent)
 isolated=call('exec.start',command='echo started; sleep 60; echo should-not-run >> restart-count',keep_workspace=True)
 task=isolated['task_id'];running_dir=pathlib.Path(isolated['managed_workspace']['path'])
 journal=worker/'tasks'/task/'process.json'
 for _ in range(50):
  if call('task.get',task_id=task).get('output',{}).get('text') and journal.exists():break
  time.sleep(.05)
 else:raise AssertionError('restart fixture command did not start')
 wrk.kill();wrk.wait();wrk=spawn(wrkargs)
 srv.kill();srv.wait();srv=spawn(srvargs);ready()
 # Wait until the NEW worker answers, not just stale connected status.
 for _ in range(180):
  try:
   v=call('task.get',task_id=task)
   if v['status']=='unknown':break
  except Exception:pass
  time.sleep(.1)
 else:raise AssertionError('restart did not mark unknown')
 assert not (running_dir/'restart-count').exists() and running_dir.is_dir()
 assert (kept_worker/'uncollected').read_text()=='keep'
 assert journal.exists(), 'first recovery must retain evidence of the interrupted process tree'
 cli('scratch','--worker','--remove',str(running_dir),ok=False)
 assert running_dir.is_dir()
 # Recovery can finish before the asynchronous inventory and maintenance
 # passes. Give the next minute tick time to move the expired entries.
 expired_paths=(expired_host,expired_worker.parent)
 deadline=time.monotonic()+90
 while any(path.exists() for path in expired_paths):
  assert time.monotonic()<deadline, f'expired scratch still present: {[str(path) for path in expired_paths if path.exists()]}'
  time.sleep(.2)
 for path,payload,text,flags,socket_path in (
  (expired_host,expired_host,'server scratch',(),sock),
  (expired_worker.parent,expired_worker,'worker scratch',('--local',),control_sock),
 ):
  storage=[str(binary),'--socket',socket_path,'storage']
  trash=json.loads(subprocess.check_output([*storage,'trash',*flags],timeout=45))
  assert not trash['errors'], trash['errors']
  matches=[item for item in trash['items'] if item['path']==str(path)]
  assert len(matches)==1 and matches[0]['rule']=='scratch_expired', matches
  restored=json.loads(subprocess.check_output([*storage,'restore',matches[0]['id'],*flags],timeout=45))
  assert restored['result']=='restored' and (payload/'output').read_text()==text
 assert journal.exists() and running_dir.is_dir() and not (running_dir/'restart-count').exists()
 assert (kept_worker/'uncollected').read_text()=='keep'
 # Reopen the same worker state after the first recovery signalled the
 # process tree. Only a successful recovery may remove its journal.
 wrk.terminate();wrk.wait(timeout=15);wrk=spawn(wrkargs)
 for _ in range(180):
  if not journal.exists():
   try:
    v=call('task.get',task_id=task)
    if v['status']=='unknown' and v['recovery'] is None:break
   except Exception:pass
  time.sleep(.1)
 else:raise AssertionError('second restart could not verify process-tree cleanup')
 for path in (kept_worker,running_dir):cli('scratch','--worker','--remove',str(path))
 assert not running_dir.exists()
 print('PASS: restart recovery protects unresolved process trees, second restart verifies release, expired scratch entered trash and restored, held outputs preserved')

 # A saved legacy policy cannot override the worker's fixed work directory.
 preserved=control('safety',restrict_paths=False,roots=[str(root)])
 assert preserved['restrict_paths'] and preserved['roots']==[str(allowed)]
 project=allowed/'project'
 project_config=source/'macrun.toml'
 project_config.write_text('remote_root = "project"\n')
 synced=json.loads(cli('sync'))
 assert pathlib.Path(synced['workspace_root'])==project
 assert (project/'watched').read_text()=='auto'
 snapshot=json.loads(cli('exec','--snapshot','--workspace-root',str(project),'--generation',synced['generation'],'pwd; wc -c < watched'))
 snap=done(snapshot['task_id'])
 assert snap['status']=='succeeded',snap
 copy=pathlib.Path(snap['result']['workspace'])
 assert copy.is_relative_to(allowed) and (copy/'watched').read_text()=='auto'
 control('task_delete',task_id=snapshot['task_id'])
 assert not copy.exists() and (project/'watched').read_text()=='auto'
 launched=json.loads(cli('exec','--workspace-root',str(project),'--generation',synced['generation'],'pwd'))
 assert done(launched['task_id'])['output']['text'].strip()==str(project)
 launched=json.loads(cli('exec','--cwd','project','pwd'))
 assert done(launched['task_id'])['output']['text'].strip()==str(project)
 launched=json.loads(cli('exec','pwd'))
 allocated=pathlib.Path(launched['managed_workspace']['path'])
 assert allocated.is_relative_to(allowed/'.macrun/w')
 assert done(launched['task_id'])['output']['text'].strip()==str(allocated)
 cli('scratch','--worker','--remove',str(allocated))
 assert 'path_denied' in cli('exec','--cwd',str(root),'touch rejected',ok=False)
 assert not (root/'rejected').exists()
 assert 'path_denied' in cli('call','file.write','--args',json.dumps({'path':str(root/'rejected'),'text':'bad'}),ok=False)
 assert not (root/'rejected').exists()
 outside=root.resolve()/'rejected-mirror'
 for destination in (str(outside), '../rejected-mirror'):
  project_config.write_text(f'remote_root = {json.dumps(destination)}\n')
  assert 'path_denied' in cli('sync',ok=False)
  assert not outside.exists()
 if sys.platform=='darwin':
  (project/'shortcut').symlink_to(root.resolve(), target_is_directory=True)
  command='printf valid > within; /bin/sh -c \'printf invalid > shortcut/rejected\''
  launched=json.loads(cli('exec','--cwd','project',command))
  assert done(launched['task_id'])['status']=='failed'
  assert (project/'within').read_text()=='valid'
  assert not (root/'rejected').exists()
 print('PASS: restricted sync and command directories, rejected outside paths, and macOS shell write limits')

 wrk.terminate();wrk.wait(timeout=10)
 # Desktop queries this same local index while the worker is stopped.
 with sqlite3.connect(f'file:{worker / "metrics.sqlite"}?mode=ro',uri=True) as db:
  rows=db.execute('SELECT summary FROM operations').fetchall()
 assert rows and any(json.loads(r[0]).get('metrics') for r in rows)
 assert not any('中文测试' in r[0] or 'should-not-run' in r[0] for r in rows)
 print('PASS: persisted offline SQLite history survives worker restart and shutdown')
 # Operational logs are JSON lines; request payloads never appear in them.
 # A live writer (or the deliberately SIGKILLed server) can leave a partial
 # trailing record. Validate every complete JSON line, not an in-flight suffix.
 records=[json.loads(line) for path in root.glob('process-*.log') for line in path.read_text().splitlines(keepends=True) if line.startswith('{') and line.endswith('\n')]
 operations=[r for r in records if r.get('event')=='operation']
 assert operations and all(r['time'].endswith('Z') and r['duration_ms']>=0 for r in operations)
 assert any(r.get('error_code')=='invalid_argument' for r in operations)
 assert any(r.get('event')=='task_finished' and r.get('status')=='timed_out' for r in records)
 assert any(r.get('event')=='task_recovered' for r in records)
 server_ids={r['request_id'] for r in operations if r['component']=='server'}
 assert any(r['request_id'] in server_ids for r in operations if r['component']=='worker')
 encoded=json.dumps(records,ensure_ascii=False)
 assert '中文测试' not in encoded and 'should-not-run' not in encoded
 print('PASS: timestamped operational logs, correlated request IDs, task lifecycle, no command/env payloads')
 print('PASS: sync/increment/deletion/watch, command env/exit/cancel/timeout/dedup, binary transfer, MCP images/session/error, server reconnect, worker restart')
 print(f'Evidence: {root}')
finally:
 for p in reversed(children):
  if p.poll() is None:
   p.terminate()
   try:p.wait(timeout=6)
   except subprocess.TimeoutExpired:p.kill();p.wait()
 for f in logs:f.close()
